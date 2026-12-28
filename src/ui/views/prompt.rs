//! Modal prompts: type-to-confirm for destructive actions, and
//! the one-line text field used for profile names and the
//! monthly budget. Drawn over everything else, and the only
//! thing that takes clicks while it is up.

use crate::core::confirm::WORD;
use crate::core::layout::Rect;

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{panel_rect, sc as scale_px, Act, FieldKind, Prompt, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, body: Rect, prompt: &Prompt) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    // Dim the window behind the prompt.
    p.fill(body, theme::BG);
    match prompt {
        Prompt::Confirm(c) => {
            // Measure the subject at the panel's real width
            // and grow the panel for it: a 48-char profile
            // name wraps to three lines, and the fixed sc(40)
            // box cut the third line mid-glyph. The panel is
            // still clamped inside the body; then the layout
            // compresses instead of overlapping.
            let w = panel_rect(body, sc(460), 0, sc(40), sc(20)).w;
            let subject_h = p
                .text_wrap_height((w - sc(44)).max(0), &c.subject, p.fonts.text)
                .max(sc(40));
            let desired_h = prompt_desired_h(s, subject_h, true);
            let panel = panel_rect(body, sc(460), desired_h, sc(40), sc(20));
            let lay = prompt_layout(panel.h, s, subject_h, true, false);
            p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
            p.text(
                Rect::new(
                    panel.x + sc(22),
                    panel.y + lay.title_y,
                    panel.w - sc(44),
                    sc(24),
                ),
                "Confirm",
                p.fonts.title,
                theme::WARN,
            );
            p.text_wrap(
                Rect::new(
                    panel.x + sc(22),
                    panel.y + lay.subject_y,
                    panel.w - sc(44),
                    lay.subject_h,
                ),
                &c.subject,
                p.fonts.text,
                theme::TEXT,
            );
            if let Some(type_y) = lay.type_y {
                p.text(
                    Rect::new(panel.x + sc(22), panel.y + type_y, panel.w - sc(44), sc(20)),
                    &format!("Type {WORD} to continue. This cannot be undone."),
                    p.fonts.small,
                    theme::MUTED,
                );
            }
            let fr = Rect::new(
                panel.x + sc(22),
                panel.y + lay.field_y,
                panel.w - sc(44),
                lay.field_h,
            );
            p.round(
                fr,
                sc(7),
                theme::BG,
                Some(if c.armed() {
                    theme::ACCENT
                } else {
                    theme::BORDER
                }),
            );
            if c.typed().is_empty() {
                p.text(
                    Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h),
                    WORD,
                    p.fonts.num,
                    theme::FAINT,
                );
            }
            // Caret and selection show only while the field
            // itself has focus; tabbing to a button hides
            // them, like a Windows dialog.
            let hit = chrome::draw_field(
                p,
                ui.scale,
                ui.caret_on,
                FieldKind::Prompt,
                Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h),
                &c.edit,
                &mut ui.prompt_scroll,
                p.fonts.num,
                theme::TEXT,
                ui.focus_act == Some(Act::PromptField),
                false,
            );
            ui.field_hits.push(hit);
            // The field is a Tab stop of its own, ring on
            // the exact field rect, so Tab can leave it for
            // the buttons and come back.
            ui.push(fr, Act::PromptField);
            ui.tip(format!("Type {WORD} here"));
            let by = panel.y + lay.button_y;
            let bw = p.text_width("Confirm", p.fonts.small) + sc(28);
            let br = Rect::new(panel.right() - sc(22) - bw, by, bw, lay.button_h);
            chrome::button(
                p,
                ui,
                br,
                "Confirm",
                Act::ConfirmAccept,
                if c.armed() {
                    chrome::BtnStyle::OnBad
                } else {
                    chrome::BtnStyle::Disabled
                },
            );
            let tip = if c.armed() {
                "Run this action".to_string()
            } else {
                format!("Type {WORD} first")
            };
            ui.tip(tip);
            let cw = p.text_width("Cancel", p.fonts.small) + sc(28);
            chrome::button(
                p,
                ui,
                Rect::new(br.x - sc(8) - cw, by, cw, lay.button_h),
                "Cancel",
                Act::ConfirmCancel,
                chrome::BtnStyle::Ghost,
            );
            ui.tip("Close without doing anything");
        }
        // The update dialog has its own view; the window
        // routes it there and never calls this with it.
        Prompt::Update { .. } => {}
        Prompt::Text {
            title,
            hint,
            value,
            act,
            error,
        } => {
            // Clamped inside the body; the layout compresses
            // to the panel it gets (the field used to overlap
            // the buttons at the old sc(120) floor).
            let panel = panel_rect(
                body,
                sc(460),
                prompt_desired_h(s, sc(20), false),
                sc(40),
                sc(20),
            );
            let lay = prompt_layout(panel.h, s, sc(20), false, error.is_some());
            p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
            p.text(
                Rect::new(
                    panel.x + sc(22),
                    panel.y + lay.title_y,
                    panel.w - sc(44),
                    sc(24),
                ),
                title,
                p.fonts.title,
                theme::TEXT,
            );
            let hint_r = Rect::new(
                panel.x + sc(22),
                panel.y + lay.subject_y,
                panel.w - sc(44),
                lay.subject_h,
            );
            p.text(hint_r, hint, p.fonts.small, theme::FAINT);
            // A clamped panel ellipsizes the hint (the range
            // a value must fall in lives there): the whole
            // of it is one hover, or one Tab, away.
            if p.text_width(hint, p.fonts.small) > hint_r.w {
                ui.push(hint_r, Act::Info("prompt-hint"));
                ui.tip(hint.to_string());
            }
            let fr = Rect::new(
                panel.x + sc(22),
                panel.y + lay.field_y,
                panel.w - sc(44),
                lay.field_h,
            );
            p.round(fr, sc(7), theme::BG, Some(theme::ACCENT));
            // The window follows the caret; long values
            // edit at any position without going blind.
            let hit = chrome::draw_field(
                p,
                ui.scale,
                ui.caret_on,
                FieldKind::Prompt,
                Rect::new(fr.x + sc(12), fr.y, fr.w - sc(24), fr.h),
                value,
                &mut ui.prompt_scroll,
                p.fonts.num,
                theme::TEXT,
                ui.focus_act == Some(Act::PromptField),
                false,
            );
            ui.field_hits.push(hit);
            ui.push(fr, Act::PromptField);
            ui.tip("Type here; Tab moves to Save and Cancel");
            if let (Some(e), Some(error_y)) = (error, lay.error_y) {
                let error_r = Rect::new(
                    panel.x + sc(22),
                    panel.y + error_y,
                    panel.w - sc(44),
                    sc(20),
                );
                p.text(error_r, e, p.fonts.small, theme::BAD);
                if p.text_width(e, p.fonts.small) > error_r.w {
                    ui.push(error_r, Act::Info("prompt-error"));
                    ui.tip(e.clone());
                }
            }
            let by = panel.y + lay.button_y;
            let bw = p.text_width("Save", p.fonts.small) + sc(28);
            let br = Rect::new(panel.right() - sc(22) - bw, by, bw, lay.button_h);
            let ok = !value.trim().is_empty();
            let _ = act;
            chrome::button(
                p,
                ui,
                br,
                "Save",
                Act::ConfirmAccept,
                if ok {
                    chrome::BtnStyle::On
                } else {
                    chrome::BtnStyle::Disabled
                },
            );
            ui.tip(if ok {
                "Save this value"
            } else {
                "Type a value first"
            });
            let cw = p.text_width("Cancel", p.fonts.small) + sc(28);
            chrome::button(
                p,
                ui,
                Rect::new(br.x - sc(8) - cw, by, cw, lay.button_h),
                "Cancel",
                Act::ConfirmCancel,
                chrome::BtnStyle::Ghost,
            );
            ui.tip("Close without saving");
        }
    }
}

/// Vertical layout of a prompt at a given panel height.
/// Full size is the old layout, with the confirm subject at
/// its measured height; a clamped panel compresses gaps,
/// field and subject in order, so sections never overlap
/// and the buttons stay inside.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PromptLayout {
    title_y: i32,
    subject_y: i32,
    subject_h: i32,
    type_y: Option<i32>,
    field_y: i32,
    field_h: i32,
    error_y: Option<i32>,
    button_y: i32,
    button_h: i32,
}

/// The panel height the full layout needs, summed from the
/// same scaled pieces it paints: scaling the unscaled total
/// once disagrees with them by a pixel at 125%/175%, which
/// compressed the layout for no reason. The text prompt
/// reserves the error line whether or not one is showing,
/// so the panel does not jump when an error appears.
fn prompt_desired_h(s: f32, subject_h: i32, confirm: bool) -> i32 {
    let sc = |v: i32| scale_px(v, s);
    if confirm {
        sc(50) + subject_h + sc(6) + sc(20) + sc(8) + sc(34) + sc(20) + sc(32) + sc(20)
    } else {
        sc(50) + subject_h + sc(10) + sc(34) + sc(8) + sc(20) + sc(6) + sc(32) + sc(20)
    }
}

fn prompt_layout(
    panel_h: i32,
    s: f32,
    subject_h: i32,
    confirm: bool,
    has_error: bool,
) -> PromptLayout {
    let sc = |v: i32| scale_px(v, s);
    let mut header_h = sc(50);
    let mut subject_h = subject_h.max(0);
    let mut gap1 = if confirm { sc(6) } else { sc(10) };
    let mut type_line = confirm;
    let mut gap2 = sc(8);
    let mut field_h = sc(34);
    let mut error_line = has_error && !confirm;
    let mut button_gap = if confirm { sc(20) } else { sc(6) };
    let mut button_h = sc(32);
    let mut pad = sc(20);
    let total = |header_h: i32,
                 subject_h: i32,
                 gap1: i32,
                 type_line: bool,
                 gap2: i32,
                 field_h: i32,
                 error_line: bool,
                 button_gap: i32,
                 button_h: i32,
                 pad: i32| {
        header_h
            + subject_h
            + gap1
            + if type_line { sc(20) + gap2 } else { 0 }
            + field_h
            + if error_line { sc(8) + sc(20) } else { 0 }
            + button_gap
            + button_h
            + pad
    };
    macro_rules! over {
        () => {
            total(
                header_h, subject_h, gap1, type_line, gap2, field_h, error_line, button_gap,
                button_h, pad,
            ) > panel_h
        };
    }
    if over!() {
        // Shave the button gap by the excess first: scaled
        // pieces can sum a pixel past the scaled total, and
        // that pixel must not collapse the whole gap.
        let excess = total(
            header_h, subject_h, gap1, type_line, gap2, field_h, error_line, button_gap, button_h,
            pad,
        ) - panel_h;
        button_gap = (button_gap - excess).max(sc(8).min(button_gap));
    }
    if over!() {
        gap1 = sc(4);
        gap2 = sc(6);
    }
    if over!() {
        field_h = sc(30);
        button_h = sc(28);
    }
    if over!() {
        header_h = sc(44);
    }
    if over!() {
        // The subject yields before the instruction line:
        // it ellipsizes on its last line instead of the
        // field painting over the buttons.
        let excess = total(
            header_h, subject_h, gap1, type_line, gap2, field_h, error_line, button_gap, button_h,
            pad,
        ) - panel_h;
        subject_h = (subject_h - excess).max(sc(16));
    }
    if over!() {
        type_line = false;
        error_line = false;
    }
    if over!() {
        subject_h = sc(16).min(subject_h);
        pad = sc(12);
    }
    // Extreme clamp: subject, field, header and buttons
    // shrink to whatever is left, in that order.
    if over!() {
        let excess = total(
            header_h, subject_h, gap1, type_line, gap2, field_h, error_line, button_gap, button_h,
            pad,
        ) - panel_h;
        let cut = excess.min(subject_h);
        subject_h -= cut;
        let excess = excess - cut;
        let cut = excess.min(field_h);
        field_h -= cut;
        let excess = excess - cut;
        let cut = excess.min(header_h);
        header_h -= cut;
        button_h = (button_h - (excess - cut)).max(0);
        pad = 0;
        gap1 = 0;
        gap2 = 0;
    }
    let subject_y = header_h;
    let mut y = subject_y + subject_h + gap1;
    let type_y = if type_line {
        let at = y;
        y += sc(20) + gap2;
        Some(at)
    } else {
        None
    };
    let field_y = y;
    y += field_h;
    let error_y = if error_line {
        let at = y + sc(8);
        Some(at)
    } else {
        None
    };
    PromptLayout {
        title_y: sc(18).min(((header_h - sc(24)) / 2).max(0)),
        subject_y,
        subject_h,
        type_y,
        field_y,
        field_h,
        error_y,
        button_y: panel_h - pad - button_h,
        button_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_content_fits_every_clamped_panel() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            // Confirm subjects of two, three and five lines,
            // and the text prompt with and without an error.
            for (subject_h, confirm, error) in [
                (scale_px(40, s), true, false),
                (scale_px(60, s), true, false),
                (scale_px(100, s), true, false),
                (scale_px(20, s), false, false),
                (scale_px(20, s), false, true),
            ] {
                for panel_h in (0..=scale_px(360, s)).step_by(5) {
                    let lay = prompt_layout(panel_h, s, subject_h, confirm, error);
                    assert!(lay.subject_y >= 0, "scale {s} h {panel_h}");
                    let mut bottom = lay.subject_y + lay.subject_h;
                    if let Some(y) = lay.type_y {
                        assert!(y >= bottom, "scale {s} h {panel_h}: {lay:?}");
                        bottom = y + scale_px(20, s);
                    }
                    assert!(lay.field_y >= bottom, "scale {s} h {panel_h}: {lay:?}");
                    bottom = lay.field_y + lay.field_h;
                    if let Some(y) = lay.error_y {
                        assert!(y >= bottom, "scale {s} h {panel_h}: {lay:?}");
                        bottom = y + scale_px(20, s);
                    }
                    assert!(
                        lay.button_y >= bottom || lay.button_h == 0,
                        "scale {s} h {panel_h}: {lay:?}"
                    );
                    assert!(
                        lay.button_y + lay.button_h <= panel_h,
                        "scale {s} h {panel_h}"
                    );
                }
            }
            // Full size is the old layout exactly: two-line
            // subject in a sc(230) panel, field at sc(124).
            let lay = prompt_layout(
                prompt_desired_h(s, scale_px(40, s), true),
                s,
                scale_px(40, s),
                true,
                false,
            );
            assert_eq!(lay.subject_y, scale_px(50, s));
            assert_eq!(lay.subject_h, scale_px(40, s));
            assert_eq!(
                lay.type_y,
                Some(scale_px(50, s) + scale_px(40, s) + scale_px(6, s))
            );
            assert_eq!(
                lay.field_y,
                scale_px(50, s)
                    + scale_px(40, s)
                    + scale_px(6, s)
                    + scale_px(20, s)
                    + scale_px(8, s)
            );
            assert_eq!(
                lay.button_y,
                prompt_desired_h(s, scale_px(40, s), true) - scale_px(52, s)
            );
            // A three-line subject grows the panel by the
            // extra line and shifts everything below it,
            // keeping the field-to-button gap exact.
            let lay = prompt_layout(
                prompt_desired_h(s, scale_px(60, s), true),
                s,
                scale_px(60, s),
                true,
                false,
            );
            assert_eq!(lay.subject_h, scale_px(60, s));
            assert_eq!(
                lay.field_y,
                scale_px(50, s)
                    + scale_px(60, s)
                    + scale_px(6, s)
                    + scale_px(20, s)
                    + scale_px(8, s)
            );
            assert_eq!(
                lay.button_y - (lay.field_y + lay.field_h),
                scale_px(20, s),
                "scale {s}"
            );
            // Text prompt full size: field at sc(80).
            let lay = prompt_layout(
                prompt_desired_h(s, scale_px(20, s), false),
                s,
                scale_px(20, s),
                false,
                true,
            );
            assert_eq!(
                lay.field_y,
                scale_px(50, s) + scale_px(20, s) + scale_px(10, s)
            );
            assert_eq!(
                lay.error_y,
                Some(lay.field_y + scale_px(34, s) + scale_px(8, s))
            );
            assert_eq!(
                lay.button_y,
                prompt_desired_h(s, scale_px(20, s), false) - scale_px(52, s)
            );
        }
    }
}
