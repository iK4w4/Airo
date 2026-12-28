//! Diagnostics: exactly what Airo thinks is true, a self-check
//! for drift between the rules and the engine, and one-click
//! copy/save of an machine-readable report. Nothing here is sent
//! anywhere — the user copies or saves it themselves.

use crate::core::diag::Report;
use crate::core::layout::{self, Rect};
use crate::model::{EngineState, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{centered_dot, Act, UiState};
use super::super::theme;

/// What the self-check card may claim. Drift is empty by
/// design while the engine is not running (there is
/// nothing to compare), so an empty drift list alone must
/// never read as green: with rate controls unavailable or
/// Block unenforced, the honest state is "cannot verify".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Card {
    Match,
    Disagree,
    CannotVerify,
}

fn card_state(snap: &Snapshot) -> Card {
    if !snap.drift.is_empty() {
        Card::Disagree
    } else if matches!(snap.engine, EngineState::Unavailable(_)) || snap.filter_error.is_some() {
        Card::CannotVerify
    } else {
        Card::Match
    }
}

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect, report: &Report) {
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
    // Nothing paints under the status bar, however short
    // the clamped window gets.
    let saved_all = p.save();
    p.clip(inner);
    ui.clip = Some(inner);

    // Header: title + the two actions.
    let hh = sc(30);
    p.text(
        Rect::new(inner.x, inner.y, sc(300), hh),
        "SELF-CHECK",
        p.fonts.small,
        theme::FAINT,
    );
    // Buttons center in the header band, like the title
    // text that fills it: top-aligned they sat high.
    let header = Rect::new(inner.x, inner.y, inner.w, hh);
    let bw = p.text_width("Save report", p.fonts.small) + sc(24);
    let sr = Rect::new(inner.right() - bw, 0, bw, sc(26)).center_in(header, sc(26));
    chrome::button(
        p,
        ui,
        sr,
        "Save report",
        Act::DiagSave,
        chrome::BtnStyle::Ghost,
    );
    ui.tip("Write airo-diagnostics.txt beside the exe");
    let cw = p.text_width("Copy report", p.fonts.small) + sc(24);
    let cr = Rect::new(sr.x - sc(8) - cw, 0, cw, sc(26)).center_in(header, sc(26));
    chrome::button(
        p,
        ui,
        cr,
        "Copy report",
        Act::DiagCopy,
        chrome::BtnStyle::Ghost,
    );
    ui.tip("Copy the plain-text report to the clipboard. Nothing is sent anywhere.");

    // Drift card: the honest half of "never fake success".
    let mut y = inner.y + hh + sc(4);
    // Capped by the room there is: a long drift list in a
    // clamped window folds into "and N more" instead of
    // painting over the status bar or starving the report.
    let drift_shown = layout::diag_drift_shown(inner.h, s, snap.drift.len());
    let drift_rows = drift_shown as i32 + i32::from(snap.drift.len() > drift_shown);
    let drift_h = layout::drift_card_h(s, drift_rows);
    let dc = Rect::new(inner.x, y, inner.w, drift_h);
    let card = card_state(snap);
    let ok = card == Card::Match;
    p.round(
        dc,
        sc(10),
        theme::SURFACE,
        Some(if ok { theme::BORDER } else { theme::WARN }),
    );
    // Centered on the title rect as a bounding rect: the
    // fixed sc(21) center sat a pixel high at 125%.
    let title_r = Rect::new(dc.x + sc(32), dc.y + sc(10), dc.w - sc(48), sc(22));
    p.dot_rect(
        centered_dot(title_r, dc.x + sc(14), sc(8)),
        if ok { theme::GOOD } else { theme::WARN },
    );
    p.text(
        title_r,
        match card {
            Card::Match => "Rules match what the engine is running",
            Card::Disagree => "The engine and your saved rules disagree",
            Card::CannotVerify => "Cannot verify the rules right now",
        },
        p.fonts.strong,
        if ok { theme::TEXT } else { theme::WARN },
    );
    let subtitle = match card {
        Card::Match => "Every Boost, Limit and Block you set is the one in force.",
        Card::Disagree => {
            "Airo will re-send the rules on the next tick; if this stays, the engine is not taking them."
        }
        Card::CannotVerify => {
            "Rate controls are off or Block is not being enforced, so this check cannot confirm your rules."
        }
    };
    let subtitle_r = Rect::new(dc.x + sc(32), dc.y + sc(30), dc.w - sc(48), sc(18));
    p.text(subtitle_r, subtitle, p.fonts.small, theme::FAINT);
    // An ellipsized subtitle keeps its full text one hover
    // — or one Tab — away.
    if p.text_width(subtitle, p.fonts.small) > subtitle_r.w {
        ui.push(subtitle_r, Act::Info("diag-subtitle"));
        ui.tip(subtitle);
    }
    for (i, d) in snap.drift.iter().take(drift_shown).enumerate() {
        p.text(
            Rect::new(
                dc.x + sc(32),
                dc.y + sc(52) + i as i32 * sc(18),
                dc.w - sc(48),
                sc(18),
            ),
            &format!("\u{2022} {d}"),
            p.fonts.small,
            theme::WARN,
        );
    }
    if snap.drift.len() > drift_shown {
        p.text(
            Rect::new(
                dc.x + sc(32),
                dc.y + sc(52) + drift_shown as i32 * sc(18),
                dc.w - sc(48),
                sc(18),
            ),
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
            p.text(
                Rect::new(list.x, ly, list.w, lh),
                key,
                p.fonts.strong,
                theme::TEXT,
            );
        } else {
            p.text(
                Rect::new(list.x, ly, sc(190), lh),
                key,
                p.fonts.small,
                theme::FAINT,
            );
            p.text(
                Rect::new(list.x + sc(190), ly, list.w - sc(190), lh),
                val,
                p.fonts.small,
                theme::TEXT,
            );
        }
    }
    p.restore(saved);
    ui.clip = None;
    p.restore(saved_all);
    chrome::scrollbar(
        p,
        ui,
        Rect::new(list.x, list.y, list.w + sc(14), list.h),
        lines.len() as i32 * lh,
        scroll,
    );
}

#[cfg(test)]
mod tests {
    use super::super::super::state::{centered_dot, sc};
    use super::{card_state, Card};
    use crate::core::layout::Rect;
    use crate::model::{EngineState, Snapshot};

    #[test]
    fn empty_drift_is_not_green_when_nothing_can_be_checked() {
        let mut snap = Snapshot::default();
        // Idle engine, no filter error, no drift: green is
        // true, there is nothing to enforce.
        assert_eq!(card_state(&snap), Card::Match);
        snap.engine = EngineState::Running;
        assert_eq!(card_state(&snap), Card::Match);
        // Rate controls unavailable: drift is empty by
        // design, and the card must not claim a match.
        snap.engine = EngineState::Unavailable("off".into());
        assert_eq!(card_state(&snap), Card::CannotVerify);
        // Block unenforced, engine fine: same.
        snap.engine = EngineState::Running;
        snap.filter_error = Some("filter engine unavailable".into());
        assert_eq!(card_state(&snap), Card::CannotVerify);
        // Real drift outranks both.
        snap.drift = vec!["x".into()];
        assert_eq!(card_state(&snap), Card::Disagree);
    }

    #[test]
    fn header_buttons_center_in_the_band() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let header = Rect::new(0, sc(14, s), sc(800, s), sc(30, s));
            let btn = Rect::new(0, 0, sc(110, s), sc(26, s)).center_in(header, sc(26, s));
            assert!(
                ((2 * btn.y + btn.h) - (2 * header.y + header.h)).abs() <= 1,
                "scale {s}"
            );
            assert!(btn.y >= header.y && btn.bottom() <= header.bottom());
        }
    }

    #[test]
    fn drift_dot_centers_on_the_title() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let title = Rect::new(sc(32, s), sc(10, s), sc(400, s), sc(22, s));
            let dot = centered_dot(title, sc(14, s), sc(8, s));
            assert!(
                ((2 * dot.y + dot.h) - (2 * title.y + title.h)).abs() <= 1,
                "scale {s}"
            );
        }
        // Exact: unchanged at 100% (17..25), a pixel down at
        // 125% where the fixed center sat high (22..32).
        let title = Rect::new(32, 10, 400, 22);
        assert_eq!(centered_dot(title, 14, 8).y, 17);
        let title = Rect::new(sc(32, 1.25), sc(10, 1.25), 400, sc(22, 1.25));
        assert_eq!(centered_dot(title, sc(14, 1.25), sc(8, 1.25)).y, 22);
    }
}
