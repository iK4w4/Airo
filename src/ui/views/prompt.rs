//! Modal prompts: type-to-confirm for destructive actions, and
//! the one-line text field used for profile names and the
//! monthly budget. Drawn over everything else, and the only
//! thing that takes clicks while it is up.

use crate::core::confirm::WORD;
use crate::core::layout::Rect;

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, Prompt, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, body: Rect, prompt: &Prompt) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    // Dim the window behind the prompt.
    p.fill(body, theme::BG);
    match prompt {
        Prompt::Confirm(c) => {
            let w = sc(460).min(body.w - sc(40));
            let h = sc(230).min(body.h - sc(20)).max(sc(120));
            let panel = Rect::new(body.x + (body.w - w) / 2, body.y + (body.h - h) / 2, w, h);
            p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
            p.text(Rect::new(panel.x + sc(22), panel.y + sc(18), panel.w - sc(44), sc(24)), "Confirm", p.fonts.title, theme::WARN);
            p.text_wrap(Rect::new(panel.x + sc(22), panel.y + sc(50), panel.w - sc(44), sc(40)), &c.subject, p.fonts.text, theme::TEXT);
            p.text(
                Rect::new(panel.x + sc(22), panel.y + sc(96), panel.w - sc(44), sc(20)),
                &format!("Type {WORD} to continue. This cannot be undone."),
                p.fonts.small,
                theme::MUTED,
            );
            let fr = Rect::new(panel.x + sc(22), panel.y + sc(124), panel.w - sc(44), sc(34));
            p.round(fr, sc(7), theme::BG, Some(if c.armed() { theme::ACCENT } else { theme::BORDER }));
            if c.typed.is_empty() {
                p.text(Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h), WORD, p.fonts.num, theme::FAINT);
            } else {
                p.text(Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h), &c.typed, p.fonts.num, theme::TEXT);
            }
            let cx = fr.x + sc(12) + p.text_width(&c.typed, p.fonts.num) + 1;
            p.line(cx, fr.y + sc(8), cx, fr.bottom() - sc(8), theme::ACCENT_SOFT);
            let by = panel.bottom() - sc(52);
            let bw = p.text_width("Confirm", p.fonts.small) + sc(28);
            let br = Rect::new(panel.right() - sc(22) - bw, by, bw, sc(32));
            chrome::button(p, ui, br, "Confirm", Act::ConfirmAccept, if c.armed() { chrome::BtnStyle::OnBad } else { chrome::BtnStyle::Ghost });
            let tip = if c.armed() { "Run this action".to_string() } else { format!("Type {WORD} first") };
            ui.tip(tip);
            let cw = p.text_width("Cancel", p.fonts.small) + sc(28);
            chrome::button(p, ui, Rect::new(br.x - sc(8) - cw, by, cw, sc(32)), "Cancel", Act::ConfirmCancel, chrome::BtnStyle::Ghost);
            ui.tip("Close without doing anything");
        }
        Prompt::Text { title, hint, value, act, error } => {
            let w = sc(460).min(body.w - sc(40));
            let h = sc(200).min(body.h - sc(20)).max(sc(120));
            let panel = Rect::new(body.x + (body.w - w) / 2, body.y + (body.h - h) / 2, w, h);
            p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
            p.text(Rect::new(panel.x + sc(22), panel.y + sc(18), panel.w - sc(44), sc(24)), title, p.fonts.title, theme::TEXT);
            p.text(Rect::new(panel.x + sc(22), panel.y + sc(50), panel.w - sc(44), sc(20)), hint, p.fonts.small, theme::FAINT);
            let fr = Rect::new(panel.x + sc(22), panel.y + sc(80), panel.w - sc(44), sc(34));
            p.round(fr, sc(7), theme::BG, Some(theme::ACCENT));
            // Caret clamped inside the field; long values show
            // their tail so typing never goes blind.
            let shown = tail_that_fits(p, value, fr.w - sc(24));
            p.text(Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h), &shown, p.fonts.num, theme::TEXT);
            let cx = (fr.x + sc(12) + p.text_width(&shown, p.fonts.num) + 1).min(fr.right() - sc(6));
            p.line(cx, fr.y + sc(8), cx, fr.bottom() - sc(8), theme::ACCENT_SOFT);
            if let Some(e) = error {
                p.text(Rect::new(panel.x + sc(22), fr.bottom() + sc(8), panel.w - sc(44), sc(20)), e, p.fonts.small, theme::BAD);
            }
            let by = panel.bottom() - sc(52);
            let bw = p.text_width("Save", p.fonts.small) + sc(28);
            let br = Rect::new(panel.right() - sc(22) - bw, by, bw, sc(32));
            let ok = !value.trim().is_empty();
            let _ = act;
            chrome::button(p, ui, br, "Save", Act::ConfirmAccept, if ok { chrome::BtnStyle::On } else { chrome::BtnStyle::Ghost });
            ui.tip("Save this value");
            let cw = p.text_width("Cancel", p.fonts.small) + sc(28);
            chrome::button(p, ui, Rect::new(br.x - sc(8) - cw, by, cw, sc(32)), "Cancel", Act::ConfirmCancel, chrome::BtnStyle::Ghost);
            ui.tip("Close without saving");
        }
    }
}

/// The tail of `value` that fits `w` pixels, so the caret end
/// of a long entry stays visible while typing.
fn tail_that_fits(p: &Paint, value: &str, w: i32) -> String {
    if p.text_width(value, p.fonts.num) <= w {
        return value.to_string();
    }
    let mut start = value.len();
    for (i, _) in value.char_indices().rev() {
        if p.text_width(&value[i..], p.fonts.num) > w {
            break;
        }
        start = i;
    }
    value[start..].to_string()
}
