//! Diagnostics: exactly what Airo thinks is true, a self-check
//! for drift between the rules and the engine, and one-click
//! copy/save of an AI-ready report. Nothing here is sent
//! anywhere — the user copies or saves it themselves.

use crate::core::diag::Report;
use crate::core::layout::{self, Rect};
use crate::model::Snapshot;

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, report: &Report) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    // Reserve the scrollbar gutter: content ends before it,
    // the thumb never paints over values.
    let inner = Rect::new(body.x + pad, body.y + sc(14), body.w - pad * 2 - sc(14), (body.h - sc(14)).max(0));
    if inner.w <= 0 || inner.h <= 0 {
        return;
    }

    // Header: title + the two actions.
    let hh = sc(30);
    p.text(Rect::new(inner.x, inner.y, sc(300), hh), "SELF-CHECK", p.fonts.small, theme::FAINT);
    let bw = p.text_width("Save report", p.fonts.small) + sc(24);
    let sr = Rect::new(inner.right() - bw, inner.y, bw, sc(26));
    chrome::button(p, ui, sr, "Save report", Act::DiagSave, chrome::BtnStyle::Ghost);
    ui.tip("Write airo-diagnostics.txt beside the exe");
    let cw = p.text_width("Copy report", p.fonts.small) + sc(24);
    let cr = Rect::new(sr.x - sc(8) - cw, inner.y, cw, sc(26));
    chrome::button(p, ui, cr, "Copy report", Act::DiagCopy, chrome::BtnStyle::Ghost);
    ui.tip("Copy the plain-text report to the clipboard. Nothing is sent anywhere.");

    // Drift card: the honest half of "never fake success".
    let mut y = inner.y + hh + sc(4);
    // Capped: a long drift list must not paint over the status
    // bar or starve the report below it.
    let drift_shown = snap.drift.len().min(6);
    let drift_h = sc(54 + drift_shown as i32 * 18 + if snap.drift.len() > drift_shown { 18 } else { 0 });
    let dc = Rect::new(inner.x, y, inner.w, drift_h);
    let ok = snap.drift.is_empty();
    p.round(dc, sc(10), theme::SURFACE, Some(if ok { theme::BORDER } else { theme::WARN }));
    p.dot(dc.x + sc(18), dc.y + sc(21), sc(4), if ok { theme::GOOD } else { theme::WARN });
    p.text(
        Rect::new(dc.x + sc(32), dc.y + sc(10), dc.w - sc(48), sc(22)),
        if ok { "Rules match what the engine is running" } else { "The engine and your saved rules disagree" },
        p.fonts.strong,
        if ok { theme::TEXT } else { theme::WARN },
    );
    p.text(
        Rect::new(dc.x + sc(32), dc.y + sc(30), dc.w - sc(48), sc(18)),
        if ok {
            "Every Boost, Limit and Block you set is the one in force."
        } else {
            "Airo will re-send the rules on the next tick; if this stays, the engine is not taking them."
        },
        p.fonts.small,
        theme::FAINT,
    );
    for (i, d) in snap.drift.iter().take(drift_shown).enumerate() {
        p.text(
            Rect::new(dc.x + sc(32), dc.y + sc(52) + i as i32 * sc(18), dc.w - sc(48), sc(18)),
            &format!("\u{2022} {d}"),
            p.fonts.small,
            theme::WARN,
        );
    }
    if snap.drift.len() > drift_shown {
        p.text(
            Rect::new(dc.x + sc(32), dc.y + sc(52) + drift_shown as i32 * sc(18), dc.w - sc(48), sc(18)),
            &format!("\u{2022} and {} more", snap.drift.len() - drift_shown),
            p.fonts.small,
            theme::WARN,
        );
    }
    y += drift_h + sc(10);

    // The report itself, as key: value lines, scrollable.
    let list = Rect::new(inner.x, y, inner.w, (inner.bottom() - y).max(0));
    let text = report.to_text();
    let lines: Vec<&str> = text.lines().collect();
    let lh = sc(20);
    let scroll = ui.scroll[5].clamp(0, ((lines.len() as i32 * lh) - list.h).max(0));
    ui.scroll[5] = scroll;
    let saved = p.save();
    p.clip(list);
    for (i, line) in lines.iter().enumerate() {
        let ly = list.y + i as i32 * lh - scroll;
        if ly + lh < list.y || ly > list.bottom() {
            continue;
        }
        let (key, val) = match line.split_once(": ") {
            Some((k, v)) => (k, v),
            None => (*line, ""),
        };
        if val.is_empty() {
            p.text(Rect::new(list.x, ly, list.w, lh), key, p.fonts.strong, theme::TEXT);
        } else {
            p.text(Rect::new(list.x, ly, sc(190), lh), key, p.fonts.small, theme::FAINT);
            p.text(Rect::new(list.x + sc(190), ly, list.w - sc(190), lh), val, p.fonts.small, theme::TEXT);
        }
    }
    p.restore(saved);
    chrome::scrollbar(p, ui, Rect::new(list.x, list.y, list.w + sc(14), list.h), lines.len() as i32 * lh, scroll);
}
