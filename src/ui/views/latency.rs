//! Latency: ping now in large type with its grade and what it
//! is good for, the supporting numbers in one row, a two-minute
//! graph, and the Guard.

use windows_sys::Win32::Foundation::COLORREF;

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::model::{Grade, LatencySnap, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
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
    match l.grade {
        _ if lossy && l.loss_pct >= 5.0 => "Packets are being lost \u{2014} expect drops and stutter",
        Grade::APlus | Grade::A if !lossy => "Great for gaming, calls and streaming",
        Grade::APlus | Grade::A | Grade::B => "Fine for calls and streaming, a little slow for competitive games",
        Grade::C => "Busy line \u{2014} streaming is fine, calls and games will lag",
        _ => "Very busy line \u{2014} everything interactive will lag",
    }
}

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let gap = sc(12);
    let l = &snap.latency;
    let alive = l.probe_alive;
    let inner = Rect::new(body.x + pad, body.y + pad, body.w - pad * 2, body.h - pad * 2);
    if inner.w <= 0 || inner.h <= 0 {
        return;
    }

    // Hero card: ping now, grade, verdict.
    let hero_h = sc(112);
    let hero = Rect::new(inner.x, inner.y, inner.w, hero_h);
    p.round(hero, sc(10), theme::SURFACE, Some(theme::BORDER));
    let hx = hero.x + sc(22);
    p.text(Rect::new(hx, hero.y + sc(14), sc(200), sc(18)), "PING NOW", p.fonts.small, theme::FAINT);
    let now = if alive { fmt::ms(l.now_ms as f64) } else { "\u{2014}".into() };
    let nw = p.text_width(&now, p.fonts.hero);
    let num_r = Rect::new(hx, hero.y + sc(30), nw + sc(4), sc(56));
    p.text(num_r, &now, p.fonts.hero, theme::TEXT);
    if alive {
        p.text(Rect::new(num_r.right() + sc(4), hero.y + sc(52), sc(40), sc(24)), "ms", p.fonts.text, theme::MUTED);
        // Grade badge.
        let gc = grade_color(l.grade);
        let br = Rect::new(num_r.right() + sc(44), hero.y + sc(44), sc(42), sc(28));
        p.round(br, sc(7), theme::SURFACE_HI, Some(gc));
        p.text_center(br, l.grade.label(), p.fonts.title, gc);
        let vx = br.right() + sc(14);
        let vw = (hero.right() - sc(22) - vx).max(0);
        p.text(Rect::new(vx, br.y, vw, br.h), verdict(l), p.fonts.text, theme::MUTED);
    } else {
        let vx = num_r.right() + sc(16);
        p.text(Rect::new(vx, hero.y + sc(44), (hero.right() - sc(22) - vx).max(0), sc(28)), "Waiting for replies from the test servers\u{2026}", p.fonts.text, theme::WARN);
    }

    // Stats row: five equal tiles.
    let ty = hero.bottom() + gap;
    let th = sc(64);
    let dash = || "\u{2014}".to_string();
    let stats: [(&str, String, &str, COLORREF); 5] = [
        ("IDLE", if l.idle_ms > 0.0 { fmt::ms(l.idle_ms as f64) } else { dash() }, "ms", theme::TEXT),
        ("ADDED BY LOAD", if alive { fmt::ms(l.extra_ms as f64) } else { dash() }, "ms", if alive { grade_color(l.grade) } else { theme::TEXT }),
        ("JITTER", if alive { fmt::ms(l.jitter_ms as f64) } else { dash() }, "ms", theme::TEXT),
        ("LOSS", if alive { format!("{:.1}", l.loss_pct) } else { dash() }, "%", if alive && l.loss_pct >= 2.0 { theme::BAD } else { theme::TEXT }),
        ("ROUTER", l.gateway_ms.map(|g| fmt::ms(g as f64)).unwrap_or_else(dash), "ms", theme::TEXT),
    ];
    let n = stats.len() as i32;
    let tw = (inner.w - gap * (n - 1)) / n;
    for (i, (label, value, unit, color)) in stats.iter().enumerate() {
        let r = if i as i32 == n - 1 { Rect::new(inner.x + i as i32 * (tw + gap), ty, inner.right() - (inner.x + i as i32 * (tw + gap)), th) } else { Rect::new(inner.x + i as i32 * (tw + gap), ty, tw, th) };
        p.round(r, sc(10), theme::SURFACE, Some(theme::BORDER));
        p.text(Rect::new(r.x + sc(14), r.y + sc(10), r.w - sc(20), sc(16)), label, p.fonts.small, theme::FAINT);
        let vw = p.text_width(value, p.fonts.num_big);
        p.text(Rect::new(r.x + sc(14), r.y + sc(28), vw + 2, sc(26)), value, p.fonts.num_big, *color);
        if value != "\u{2014}" {
            p.text(Rect::new(r.x + sc(14) + vw + sc(4), r.y + sc(32), sc(30), sc(22)), unit, p.fonts.small, theme::MUTED);
        }
    }

    // Bottom row: the Guard (with the rate engine) at left.
    let bottom_h = sc(32);
    let by = inner.bottom() - bottom_h;
    if chrome::engine_ok(snap) {
        let gw = p.text_width("Latency Guard", p.fonts.text) + sc(8) + sc(36);
        let gr = Rect::new(inner.x, by, gw, bottom_h);
        chrome::switch_labeled(p, ui, gr, "Latency Guard", l.guard_on, Act::Guard);
        ui.tip("While Focus is on, trims the background budget whenever their traffic raises your ping, and gives it back when the line is clean.");
        let status = if !l.guard_on {
            "Off \u{2014} Focus keeps its full background budget".to_string()
        } else if !snap.focus {
            "Works while Focus is on: trims background traffic when it raises your ping".to_string()
        } else if l.guard_mult < 0.995 {
            format!("Protecting ping \u{2014} background trimmed to {}%", (l.guard_mult * 100.0).round() as i32)
        } else {
            "Watching \u{2014} the line is clean".to_string()
        };
        p.text(Rect::new(gr.right() + sc(16), by, (inner.right() - gr.right() - sc(16)).max(0), bottom_h), &status, p.fonts.small, theme::MUTED);
    }

    // Graph card fills what is left.
    let gy = ty + th + gap;
    let gh = by - gap - gy;
    if gh >= sc(90) {
        let gr = Rect::new(inner.x, gy, inner.w, gh);
        p.round(gr, sc(10), theme::SURFACE, Some(theme::BORDER));
        p.text(Rect::new(gr.x + sc(16), gr.y + sc(10), sc(240), sc(18)), "LAST 2 MINUTES", p.fonts.small, theme::FAINT);
        // Legend, right.
        let lx = gr.right() - sc(16) - sc(190);
        p.round(Rect::new(lx, gr.y + sc(17), sc(10), sc(3)), 1, theme::MUTED, None);
        p.text(Rect::new(lx + sc(16), gr.y + sc(10), sc(60), sc(18)), "Idle", p.fonts.small, theme::FAINT);
        p.round(Rect::new(lx + sc(64), gr.y + sc(17), sc(10), sc(3)), 1, theme::ACCENT, None);
        p.text(Rect::new(lx + sc(80), gr.y + sc(10), sc(110), sc(18)), "Under load", p.fonts.small, theme::FAINT);
        let plot = Rect::new(gr.x + sc(16), gr.y + sc(36), gr.w - sc(32), gr.h - sc(36) - sc(14));
        graph(p, l, plot);
    }
}

fn graph(p: &Paint, l: &LatencySnap, r: Rect) {
    if r.w <= 10 || r.h <= 20 {
        return;
    }
    // A tidy scale: the next step above the highest sample.
    let peak = l.ring.iter().filter_map(|(v, _)| *v).fold(0.0f32, f32::max).max(l.idle_ms * 1.5);
    let steps = [20.0, 40.0, 60.0, 100.0, 150.0, 200.0, 300.0, 500.0, 1000.0, 2000.0];
    let max_ms = steps.iter().copied().find(|&s| s >= peak).unwrap_or(2000.0);
    let y = |ms: f32| r.bottom() - ((ms / max_ms).clamp(0.0, 1.0) * r.h as f32) as i32;
    let lw = p.fonts.s(54);
    for f in [1.0f32, 0.5] {
        let gy = y(max_ms * f);
        p.line(r.x, gy, r.right() - lw, gy, theme::BORDER);
        p.text_right(Rect::new(r.right() - lw + p.fonts.s(4), gy - p.fonts.s(8), lw - p.fonts.s(4), p.fonts.s(16)), &format!("{:.0} ms", max_ms * f), p.fonts.small, theme::FAINT);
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
    // Fixed time axis: newest sample at the right edge, so the
    // graph scrolls instead of stretching as history fills.
    let cap = crate::model::LATENCY_RING;
    let step = plot_w as f32 / (cap - 1) as f32;
    let start = cap.saturating_sub(l.ring.len());
    // Segments break at timeouts and where load starts or stops,
    // so a line never bridges a gap or changes color mid-run.
    let mut seg: Vec<(i32, i32)> = Vec::new();
    let mut seg_loaded = false;
    let flush = |seg: &mut Vec<(i32, i32)>, loaded: bool| {
        if seg.len() >= 2 {
            p.polyline_aa(seg, if loaded { theme::ACCENT } else { theme::MUTED }, if loaded { 2.0 } else { 1.5 });
        } else if seg.len() == 1 {
            p.dot(seg[0].0, seg[0].1, 1, if loaded { theme::ACCENT } else { theme::MUTED });
        }
        seg.clear();
    };
    for (i, (v, loaded)) in l.ring.iter().enumerate() {
        let x = r.x + ((start + i) as f32 * step) as i32;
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
