//! Game Boost: five reversible system tweaks, one card each.
//! The whole card toggles; its right side states what Windows
//! actually has now.

use crate::core::layout::{self, Rect};
use crate::model::{Snapshot, TweakPhase};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let x = body.x + pad;
    let w = body.w - pad * 2;
    let mut y = body.y + pad;

    p.text(
        Rect::new(x, y, w, sc(20)),
        "Each change is saved first and put back exactly when you switch it off or quit Airo.",
        p.fonts.small,
        theme::FAINT,
    );
    y += sc(30);

    let rh = sc(64);
    let gap = sc(8);
    // Scroll when the window is too short for every card.
    let total = (snap.tweaks.len() as i32 * (rh + gap) - gap).max(0);
    let view = Rect::new(body.x, y, body.w, (body.bottom() - y).max(0));
    let scroll = ui.scroll[3].clamp(0, (total - view.h).max(0));
    ui.scroll[3] = scroll;
    let saved = p.save();
    p.clip(view);
    ui.clip = Some(view);
    for (i, row) in snap.tweaks.iter().enumerate() {
        let rr = Rect::new(x, y + i as i32 * (rh + gap) - scroll, w, rh);
        if rr.bottom() <= view.y || rr.y >= view.bottom() {
            continue;
        }
        let id = row.id;
        let idx = ui.next();
        let hov = ui.hovered(idx);
        let on = row.phase == TweakPhase::On;
        p.round(rr, sc(10), if hov { theme::SURFACE_HI } else { theme::SURFACE }, Some(if on { theme::ACCENT } else { theme::BORDER }));

        let sw = sc(36);
        let sr = Rect::new(rr.right() - sc(18) - sw, rr.y + (rh - sc(20)) / 2, sw, sc(20));

        let (detail, color) = match row.phase {
            TweakPhase::Off => (String::new(), theme::MUTED),
            TweakPhase::On => (if row.detail.is_empty() { id.on_word().to_string() } else { row.detail.clone() }, theme::GOOD),
            TweakPhase::Working => ("Applying\u{2026}".to_string(), theme::WARN),
            TweakPhase::Failed => (if row.detail.is_empty() { "Failed".to_string() } else { format!("Failed: {}", row.detail) }, theme::BAD),
        };
        // The status is free text (a failure reason can be long):
        // give it the width it measures, keeping a floor for the
        // title and hint, instead of clipping its left edge.
        let room = (sr.x - sc(16) - (rr.x + sc(18)) - sc(240)).max(sc(120));
        let detail_w = (p.text_width(&detail, p.fonts.small) + sc(4)).min(room);
        let text_w = (sr.x - sc(16) - detail_w - (rr.x + sc(18))).max(sc(80));
        p.text(Rect::new(rr.x + sc(18), rr.y + sc(12), text_w, sc(20)), id.label(), p.fonts.strong, theme::TEXT);
        p.text(Rect::new(rr.x + sc(18), rr.y + sc(34), text_w, sc(18)), id.hint(), p.fonts.small, theme::FAINT);
        p.text_right(Rect::new(sr.x - sc(16) - detail_w, rr.y, detail_w, rh), &detail, p.fonts.small, color);
        if row.phase == TweakPhase::Working {
            // Three dots in place of the switch while Windows works.
            for k in 0..3 {
                p.dot(sr.x + sc(8) + k * sc(10), sr.y + sr.h / 2, sc(2), theme::WARN);
            }
            ui.push(rr.intersect(view), Act::None);
        } else {
            chrome::draw_switch(p, ui, sr, on, hov);
            ui.push(rr.intersect(view), Act::Tweak(id));
        }
    }
    ui.clip = None;
    p.restore(saved);
    chrome::scrollbar(p, ui, view, total, scroll);
}
