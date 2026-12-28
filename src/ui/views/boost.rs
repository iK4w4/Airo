//! Game Boost: five reversible system tweaks, one card each.
//! The whole card toggles; its right side states what Windows
//! actually has now.

use crate::core::layout::{self, Rect};
use crate::model::{Snapshot, TweakPhase};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, ListStop, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let x = body.x + pad;
    let w = body.w - pad * 2;
    let mut y = body.y + pad;

    // The intro wraps instead of ellipsizing its tail in a
    // clamped window; the cards start below however many
    // lines it took, and the usual one-line layout is exact.
    let intro =
        "Each change is saved first and put back exactly when you switch it off or quit Airo.";
    let intro_h = p.text_wrap_height(w.max(0), intro, p.fonts.small);
    p.text_wrap(
        Rect::new(x, y, w, intro_h.max(sc(20))),
        intro,
        p.fonts.small,
        theme::FAINT,
    );
    y += (intro_h + sc(10)).max(sc(30));

    let rh = sc(64);
    let gap = sc(8);
    // Scroll when the window is too short for every card.
    let total = (snap.tweaks.len() as i32 * (rh + gap) - gap).max(0);
    let view = Rect::new(body.x, y, body.w, (body.bottom() - y).max(0));
    ui.list_clip = Some(view);
    let scroll = ui.scroll[3].clamp(0, (total - view.h).max(0));
    ui.scroll[3] = scroll;
    let saved = p.save();
    p.clip(view);
    ui.clip = Some(view);
    for (i, row) in snap.tweaks.iter().enumerate() {
        // Every card is a recorded Tab stop, painted or not,
        // so Tab follows focus below the fold in a short
        // window (see ListStop). A working card keeps its
        // stop and identity: dispatch already refuses to
        // toggle it mid-apply, and dropping the stop made
        // the next Tab restart at the header while the
        // switch the user just pressed was still working.
        ui.list_stops.push(ListStop {
            act: Act::Tweak(row.id),
            col: 0,
            top: i as i32 * (rh + gap),
            h: rh,
            view_h: view.h,
            max_scroll: (total - view.h).max(0),
            slot: 3,
        });
        let rr = Rect::new(x, y + i as i32 * (rh + gap) - scroll, w, rh);
        if rr.bottom() <= view.y || rr.y >= view.bottom() {
            continue;
        }
        let id = row.id;
        let idx = ui.next();
        let hov = ui.hovered(idx);
        let on = row.phase == TweakPhase::On;
        p.round(
            rr,
            sc(10),
            if hov {
                theme::SURFACE_HI
            } else {
                theme::SURFACE
            },
            Some(if on { theme::ACCENT } else { theme::BORDER }),
        );

        let sw = sc(36);
        let sr = Rect::new(
            rr.right() - sc(18) - sw,
            rr.y + (rh - sc(20)) / 2,
            sw,
            sc(20),
        );

        let (detail, color) = match row.phase {
            TweakPhase::Off => (String::new(), theme::MUTED),
            TweakPhase::On => (
                if row.detail.is_empty() {
                    id.on_word().to_string()
                } else {
                    row.detail.clone()
                },
                theme::GOOD,
            ),
            TweakPhase::Working => ("Applying\u{2026}".to_string(), theme::WARN),
            TweakPhase::Failed => (
                if row.detail.is_empty() {
                    "Failed".to_string()
                } else {
                    format!("Failed: {}", row.detail)
                },
                theme::BAD,
            ),
        };
        // The status is free text (a failure reason can be long):
        // give it the width it measures, keeping a floor for the
        // title and hint, instead of clipping its left edge.
        // No width floors: in a clamped window the floors
        // made the title paint under the status and the
        // status under the switch. Ellipsized text rides
        // whole in the card's tooltip instead.
        let room = (sr.x - sc(16) - (rr.x + sc(18)) - sc(240)).max(0);
        let detail_w = (p.text_width(&detail, p.fonts.small) + sc(4)).min(room);
        let text_w = (sr.x - sc(16) - detail_w - (rr.x + sc(18))).max(0);
        // Title and hint center as one block, the same rule
        // as the switch: separate scaled offsets drifted a
        // pixel apart from it at 125%/175%.
        let (title_y, hint_y) = layout::boost_text_tops(rh, s);
        p.text(
            Rect::new(rr.x + sc(18), rr.y + title_y, text_w, sc(20)),
            id.label(),
            p.fonts.strong,
            theme::TEXT,
        );
        p.text(
            Rect::new(rr.x + sc(18), rr.y + hint_y, text_w, sc(18)),
            id.hint(),
            p.fonts.small,
            theme::FAINT,
        );
        p.text_right(
            Rect::new(sr.x - sc(16) - detail_w, rr.y, detail_w, rh),
            &detail,
            p.fonts.small,
            color,
        );
        if row.phase == TweakPhase::Working {
            // Three dots in place of the switch while Windows
            // works, centered as one block in the switch rect:
            // fixed centers left margins 7/6 at 125% and 10/9
            // at 175%, half a pixel high. Odd slack lands
            // right and below, like every other centering.
            let d = sc(4);
            let pitch = sc(10);
            let span = pitch * 2 + d;
            let x0 = sr.x + (sr.w - span) / 2;
            for k in 0..3 {
                p.dot_rect(
                    Rect::new(x0 + k * pitch, 0, d, d).center_in(sr, d),
                    theme::WARN,
                );
            }
            // Inert while it works (dispatch refuses the
            // toggle), but the same identity, so focus and
            // its ring survive the working spell.
            ui.push_ring(rr.intersect(view), Act::Tweak(id), sr);
        } else {
            chrome::draw_switch(p, ui, sr, on, hov);
            // The whole card toggles; the ring hugs the
            // switch, not the card over its title and hint.
            ui.push_ring(rr.intersect(view), Act::Tweak(id), sr);
        }
        // The whole card explains itself: title, hint and
        // status ellipsize in a clamped window, and a
        // failure reason had nowhere whole to be read.
        ui.tip(match row.phase {
            TweakPhase::Working => {
                format!("Applying\u{2026} {}: {}", id.label(), id.hint())
            }
            TweakPhase::Failed => format!(
                "{}: {}. {} Click to try again.",
                id.label(),
                detail,
                id.hint()
            ),
            TweakPhase::On => format!(
                "{} is on ({}). {} Click to switch it off.",
                id.label(),
                detail,
                id.hint()
            ),
            TweakPhase::Off => {
                format!(
                    "{} is off. {} Click to switch it on.",
                    id.label(),
                    id.hint()
                )
            }
        });
    }
    ui.clip = None;
    p.restore(saved);
    chrome::scrollbar(p, ui, view, total, scroll);
}

#[cfg(test)]
mod tests {
    use super::super::super::state::sc;
    use crate::core::layout::Rect;

    #[test]
    fn working_dots_center_as_one_block() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let sr = Rect::new(0, 0, sc(36, s), sc(20, s));
            let d = sc(4, s);
            let pitch = sc(10, s);
            let span = pitch * 2 + d;
            let x0 = sr.x + (sr.w - span) / 2;
            let left = x0 - sr.x;
            let right = sr.right() - (x0 + span);
            // Margins equal within the odd pixel, slack right
            // (was 7/6 at 125%, 10/9 at 175%).
            assert!(right >= left && right - left <= 1, "scale {s}");
            let dot = Rect::new(x0, 0, d, d).center_in(sr, d);
            assert!((2 * dot.y + dot.h - sr.h).abs() <= 1, "scale {s}");
            assert!(sr.h - dot.bottom() >= dot.y - sr.y, "scale {s}");
        }
    }
}
