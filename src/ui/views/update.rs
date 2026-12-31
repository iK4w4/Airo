//! The update dialog: what changed (styled release notes,
//! scrollable), download progress, and one control per job —
//! Install, Later, Dismiss. Drawn over everything else like a
//! prompt; the notes are parsed blocks rendered as text only,
//! never raw markdown. Geometry comes from
//! `core::update::update_dialog_layout`: compressed in steps
//! so a clamped panel (200% in a small window) keeps a usable
//! notes viewport, notes-less phases shrink to content, and
//! the progress row is always reserved with a release so the
//! notes never shift when the download starts.

use crate::app::UpdatePhase;
use crate::core::layout::Rect;
use crate::core::update::{
    checksum_preflight, notes_thumb_h, parse_notes, progress_label, progress_percent,
    update_button_widths, update_dialog_inner_w, update_dialog_layout, NoteBlock, NoteSpan,
};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{scrollbar_grab, Act, Prompt, UiState};
use super::super::theme;

/// One wrapped visual line of the notes.
struct Line {
    /// (text, bold, code) pieces, left to right.
    pieces: Vec<(String, bool, bool)>,
    /// Heading/section lines render larger and accent-tinted.
    kind: LineKind,
    /// Extra height above this line (section spacing).
    gap_before: i32,
    /// Bullet nesting level.
    level: u8,
}

#[derive(Clone, Copy, PartialEq)]
enum LineKind {
    Heading,
    Section,
    Bullet,
    Para,
}

/// The font a notes line is measured AND drawn with: one
/// function for both, so they can never disagree. Headings
/// use the title font, sections the heading font — both
/// larger than body text; bold inside a heading stays in the
/// heading font.
fn line_font(
    p: &Paint,
    kind: LineKind,
    bold: bool,
    code: bool,
) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    match kind {
        LineKind::Heading => p.fonts.title,
        LineKind::Section => p.fonts.heading,
        _ if bold => p.fonts.strong,
        _ if code => p.fonts.num,
        _ => p.fonts.text,
    }
}

pub fn draw(p: &Paint, ui: &mut UiState, body: Rect, phase: &UpdatePhase, scroll: i32) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    // Dim the window behind the dialog, like a prompt.
    p.fill(body, theme::BG);

    let current = env!("CARGO_PKG_VERSION");
    // A release that cannot install (no exe, no checksum,
    // implausible size) says so in the dialog and offers no
    // Install button: no dead-end click.
    let preflight_error = match phase {
        UpdatePhase::Available { release, .. } => checksum_preflight(release).err(),
        _ => None,
    };
    let (title, subtitle) = match phase {
        UpdatePhase::Checking => (
            "Checking for updates".to_string(),
            format!("This copy is version {current}."),
        ),
        UpdatePhase::Available { release, .. } => (
            format!("Airo {} is available", release.version),
            format!(
                "This copy is version {current}. Nothing downloads until you click Install. Game Boost tweaks turn off for the update and stay off after it."
            ),
        ),
        UpdatePhase::UpToDate => (
            "You're up to date".to_string(),
            format!("Version {current} is the latest release."),
        ),
        UpdatePhase::Failed { release, .. } => match release {
            Some(release) => (
                format!("Couldn't install Airo {}", release.version),
                format!("This copy is version {current}."),
            ),
            None => (
                "Update check".to_string(),
                format!("This copy is version {current}."),
            ),
        },
        UpdatePhase::Downloading { release, .. } => (
            format!("Downloading Airo {}", release.version),
            "Keep Airo open. The download is checked before anything is installed.".to_string(),
        ),
        UpdatePhase::Verifying { release } => (
            format!("Checking Airo {}", release.version),
            "Verifying the download against its SHA-256 checksum.".to_string(),
        ),
        UpdatePhase::Installing { release } => (
            format!("Installing Airo {}", release.version),
            "Airo will close and reopen itself. Your settings and rules stay as they are. Game Boost tweaks turn off and stay off after the update."
                .to_string(),
        ),
        UpdatePhase::Idle => (
            "Updates".to_string(),
            format!("This copy is version {current}."),
        ),
    };
    let error_message: Option<String> = match phase {
        UpdatePhase::Failed { message, .. } => Some(message.clone()),
        _ => preflight_error.clone(),
    };
    let has_notes = phase.release().is_some();
    // Measure wrapped subtitle/error at the inner width they
    // will really be drawn at: lay out, re-measure at that
    // layout's inner width, lay out again (the step, and so
    // the padding, can change with the measured heights).
    // Heights cap at four lines; a clamped panel ellipsizes
    // and the full text rides as a tooltip.
    let measure = |inner: i32| {
        let subtitle_h = p
            .text_wrap_height(inner, &subtitle, p.fonts.small)
            .clamp(sc(16), sc(64));
        let error_h = match &error_message {
            Some(message) => p
                .text_wrap_height(inner, message, p.fonts.small)
                .clamp(sc(16), sc(64)),
            None => 0,
        };
        (subtitle_h, error_h)
    };
    let mut inner = update_dialog_inner_w(body, s, 0);
    let (mut subtitle_h, mut error_h) = measure(inner);
    let mut lay = update_dialog_layout(body, s, has_notes, subtitle_h, error_h);
    for _ in 0..2 {
        if lay.title.w == inner {
            break;
        }
        inner = lay.title.w;
        (subtitle_h, error_h) = measure(inner);
        lay = update_dialog_layout(body, s, has_notes, subtitle_h, error_h);
    }
    let panel = lay.panel;
    p.round(panel, sc(12), theme::SURFACE, Some(theme::BORDER_HI));
    // Swallow clicks on the panel itself (controls pushed
    // after win).
    ui.push(panel, Act::None);

    p.text(lay.title, &title, p.fonts.title, theme::TEXT);
    p.text_wrap(lay.subtitle, &subtitle, p.fonts.small, theme::FAINT);
    // Ellipsized subtitle / error text keeps its full
    // wording one hover — or one Tab — away, as an
    // informational stop after the dialog's buttons.
    if lay.subtitle.h > 0 && lay.subtitle.h < subtitle_h {
        ui.push(lay.subtitle, Act::Info("update-subtitle"));
        ui.tip(subtitle.clone());
    }
    if let Some(message) = &error_message {
        if lay.error.h > 0 {
            p.text_wrap(lay.error, message, p.fonts.small, theme::BAD);
            if lay.error.h < error_h {
                ui.push(lay.error, Act::Info("update-error"));
                ui.tip(message.clone());
            }
        }
    }

    // Progress row: always reserved with a release, drawn
    // while downloading/verifying, quiet otherwise. The
    // label always gets a full small-font line: stacked under
    // the bar when the row is tall enough, beside it in the
    // tightest step's one-line row.
    if lay.progress.h > 0 {
        match phase {
            UpdatePhase::Downloading { done, total, .. } => {
                let label = progress_label(*done, *total);
                let bar_h = sc(8).min(lay.progress.h);
                let (bar, label_rect) = if lay.progress.h >= sc(22) {
                    let block_h = bar_h + sc(4) + sc(16);
                    let y = lay.progress.y + (lay.progress.h - block_h).max(0) / 2;
                    (
                        Rect::new(lay.progress.x, y, lay.progress.w, bar_h),
                        Rect::new(lay.progress.x, y + bar_h + sc(4), lay.progress.w, sc(16)),
                    )
                } else {
                    let label_w = p
                        .text_width(&label, p.fonts.small)
                        .min((lay.progress.w - sc(8)).max(0));
                    let bar_w = (lay.progress.w - label_w - sc(8)).max(0);
                    (
                        Rect::new(
                            lay.progress.x,
                            lay.progress.y + (lay.progress.h - bar_h) / 2,
                            bar_w,
                            bar_h,
                        ),
                        Rect::new(
                            lay.progress.x + bar_w + sc(8),
                            lay.progress.y,
                            label_w,
                            lay.progress.h,
                        ),
                    )
                };
                p.round(bar, sc(4), theme::BG, Some(theme::BORDER));
                let fill_w =
                    (bar.w as i64 * i64::from(progress_percent(*done, *total)) / 100) as i32;
                if fill_w > 0 {
                    p.round(
                        Rect::new(bar.x, bar.y, fill_w, bar.h),
                        sc(4),
                        theme::ACCENT,
                        None,
                    );
                }
                if label_rect.h >= sc(16) {
                    p.text(label_rect, &label, p.fonts.small, theme::MUTED);
                }
            }
            UpdatePhase::Verifying { .. } | UpdatePhase::Installing { .. } => {
                // Centered in the reserved row, not pinned to
                // its top with the label's space blank below.
                let bar_h = sc(8).min(lay.progress.h);
                let bar = Rect::new(
                    lay.progress.x,
                    lay.progress.y + (lay.progress.h - bar_h) / 2,
                    lay.progress.w,
                    bar_h,
                );
                p.round(bar, sc(4), theme::BG, Some(theme::BORDER));
                p.round(bar, sc(4), theme::ACCENT, None);
            }
            _ => {}
        }
    }

    // Release notes, scrollable, clipped to their box.
    if let Some(release) = phase.release() {
        draw_notes(p, ui, lay.notes, &release.notes, scroll);
    } else {
        ui.update_max_scroll = 0;
        ui.update_scrollbar = None;
    }

    // Buttons, right-aligned as one row: Dismiss, Later,
    // Install — one control per job. Widths are measured, so
    // the row's right edge lands exactly on the panel padding
    // at every scale; on a narrow panel the padding yields
    // first, then the buttons share the width.
    let installable = preflight_error.is_none();
    let buttons: Vec<(&str, Act, chrome::BtnStyle, &str)> = match phase {
        UpdatePhase::Available { .. } if installable => vec![
            (
                "Dismiss",
                Act::UpdateDismiss,
                chrome::BtnStyle::Ghost,
                "Never offer this version again",
            ),
            (
                "Later",
                Act::UpdateLater,
                chrome::BtnStyle::Ghost,
                "Remind me next time Airo opens",
            ),
            (
                "Install",
                Act::UpdateInstall,
                chrome::BtnStyle::On,
                "Download, check and install this version",
            ),
        ],
        UpdatePhase::Available { .. } => vec![
            (
                "Dismiss",
                Act::UpdateDismiss,
                chrome::BtnStyle::Ghost,
                "Never offer this version again",
            ),
            (
                "Close",
                Act::UpdateLater,
                chrome::BtnStyle::On,
                "Close this dialog",
            ),
        ],
        UpdatePhase::Failed {
            release: Some(_),
            retryable: true,
            ..
        } => vec![
            (
                "Dismiss",
                Act::UpdateDismiss,
                chrome::BtnStyle::Ghost,
                "Never offer this version again",
            ),
            (
                "Later",
                Act::UpdateLater,
                chrome::BtnStyle::Ghost,
                "Remind me next time Airo opens",
            ),
            (
                "Install",
                Act::UpdateInstall,
                chrome::BtnStyle::On,
                "Try downloading and installing again",
            ),
        ],
        UpdatePhase::Failed {
            release: Some(_), ..
        } => vec![
            (
                "Dismiss",
                Act::UpdateDismiss,
                chrome::BtnStyle::Ghost,
                "Never offer this version again",
            ),
            (
                "Close",
                Act::UpdateLater,
                chrome::BtnStyle::On,
                "Close this dialog",
            ),
        ],
        UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Verifying { .. } => {
            vec![(
                "Cancel",
                Act::UpdateCancel,
                chrome::BtnStyle::Ghost,
                "Stop it now; nothing is installed",
            )]
        }
        UpdatePhase::Installing { .. } => vec![],
        _ => vec![(
            "Close",
            Act::UpdateLater,
            chrome::BtnStyle::On,
            "Close this dialog",
        )],
    };
    let inner_w = (panel.w - lay.pad_x * 2).max(0);
    let natural: Vec<i32> = buttons
        .iter()
        .map(|(label, ..)| p.text_width(label, p.fonts.small) + sc(28))
        .collect();
    let shrunk: Vec<i32> = buttons
        .iter()
        .map(|(label, ..)| p.text_width(label, p.fonts.small) + sc(12))
        .collect();
    let (widths, gap) = update_button_widths(&natural, &shrunk, inner_w, sc(8));
    let row_w = widths.iter().sum::<i32>() + gap * (widths.len().saturating_sub(1) as i32);
    let mut x = panel.right() - lay.pad_x - row_w;
    for ((label, act, style, tip), w) in buttons.into_iter().zip(widths) {
        // A zero-width button is no control at all: no region,
        // no Tab stop.
        if w > 0 && lay.button_h > 0 {
            chrome::button(
                p,
                ui,
                Rect::new(x, lay.button_y, w, lay.button_h),
                label,
                act,
                style,
            );
            ui.tip(tip);
        }
        x += w + gap;
    }
}

/// Wrap and draw the notes inside `box`, honoring `scroll`.
/// Records the real scroll range and scrollbar geometry on
/// the UI state so wheel, keys, drag and track clicks clamp
/// to what is real.
fn draw_notes(p: &Paint, ui: &mut UiState, box_: Rect, notes: &str, scroll: i32) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    if box_.w <= 0 || box_.h <= 0 {
        ui.update_max_scroll = 0;
        ui.update_scrollbar = None;
        return;
    }
    // A quiet inset surface for the notes, like the banner.
    p.round(box_, sc(7), theme::BG, Some(theme::BORDER));
    let gutter = sc(14);
    // The inset yields in a clamped viewport so two full
    // notes lines fit the floor height the layout reserved.
    let inset_y = sc(10).min(((box_.h - 2 * sc(19)) / 2).max(sc(4)));
    let text_box = Rect::new(
        box_.x + sc(14),
        box_.y + inset_y,
        (box_.w - sc(14) - gutter).max(0),
        (box_.h - inset_y * 2).max(0),
    );
    // Parsed notes cached by exact text: repaints are cheap.
    let blocks: Vec<NoteBlock> = match &ui.update_notes_cache {
        Some((cached, blocks)) if cached == notes => blocks.clone(),
        _ => {
            let blocks = parse_notes(notes);
            ui.update_notes_cache = Some((notes.to_string(), blocks.clone()));
            blocks
        }
    };
    let lines = if blocks.is_empty() {
        vec![Line {
            pieces: vec![("No release notes were given.".into(), false, false)],
            kind: LineKind::Para,
            gap_before: 0,
            level: 0,
        }]
    } else {
        wrap_blocks(p, ui, &blocks, text_box.w)
    };
    let line_h = |kind: LineKind| match kind {
        LineKind::Heading => sc(24),
        LineKind::Section => sc(22),
        _ => sc(19),
    };
    let total_h: i32 = lines.iter().map(|l| l.gap_before + line_h(l.kind)).sum();
    let max_scroll = (total_h - text_box.h).max(0);
    ui.update_max_scroll = max_scroll;
    let scroll = scroll.clamp(0, max_scroll);
    // Write the clamp back: a resize that shrinks the range
    // must not leave the stored scroll past the end, where
    // the next wheel tick would jump.
    if let Some(Prompt::Update { scroll: stored }) = &mut ui.prompt {
        *stored = scroll;
    }

    let saved = p.save();
    p.clip(text_box);
    let mut y = text_box.y - scroll;
    for line in &lines {
        y += line.gap_before;
        let h = line_h(line.kind);
        if y + h >= text_box.y && y <= text_box.bottom() {
            draw_line(p, ui, text_box.x, y, text_box.w, h, line);
        }
        y += h;
    }
    p.restore(saved);

    // Scrollbar in the gutter, only when it scrolls: thumb
    // draggable, track click jumps, grab strip clamped to
    // the gutter like every other scrollbar.
    if max_scroll > 0 && text_box.h > 0 {
        let track = Rect::new(
            box_.right() - sc(10),
            box_.y + sc(4),
            sc(6),
            (box_.h - sc(8)).max(0),
        );
        let thumb_h = notes_thumb_h(track.h, text_box.h, total_h, s);
        let ty = track.y
            + ((scroll as f32 / max_scroll as f32) * (track.h - thumb_h) as f32).round() as i32;
        let thumb = Rect::new(track.x, ty, track.w, thumb_h);
        // (w + 1) / 2 for a true pill at odd widths, and
        // FAINT idle like the list scrollbar: BORDER_HI was
        // 1.68:1 on the track.
        p.round(track, (track.w + 1) / 2, theme::SURFACE, None);
        p.round(thumb, (track.w + 1) / 2, theme::FAINT, None);
        let grab = scrollbar_grab(track, box_, s);
        ui.update_scrollbar = Some((track, thumb, grab, total_h, text_box.h));
    } else {
        ui.update_scrollbar = None;
    }
}

fn draw_line(p: &Paint, ui: &UiState, x: i32, y: i32, w: i32, h: i32, line: &Line) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let (color, indent) = match line.kind {
        LineKind::Heading => (theme::TEXT, 0),
        LineKind::Section => (theme::ACCENT_SOFT, 0),
        LineKind::Bullet => (theme::TEXT, sc(16) + sc(14) * i32::from(line.level)),
        LineKind::Para => (theme::TEXT, 0),
    };
    if line.kind == LineKind::Bullet {
        // The bullet dot is centered in its indent segment,
        // as a bounding rect, like every other dot.
        let d = sc(5);
        let segment_x = x + sc(14) * i32::from(line.level);
        p.dot_rect(
            Rect::new(segment_x + (sc(16) - d) / 2, y + (h - d) / 2, d, d),
            theme::ACCENT,
        );
    }
    let mut cx = x + indent;
    let right = x + w;
    for (text, bold, code) in &line.pieces {
        if text.is_empty() || cx >= right {
            continue;
        }
        let f = line_font(p, line.kind, *bold, *code);
        let piece_w = p.text_width(text, f);
        p.text(
            Rect::new(cx, y, (right - cx).max(0), h),
            text,
            f,
            if *code && line.kind != LineKind::Heading && line.kind != LineKind::Section {
                theme::ACCENT_SOFT
            } else {
                color
            },
        );
        cx += piece_w;
    }
}

/// Word-wrap styled blocks to `width`. Words keep their span's
/// bold/code; a word wider than the line is hard-broken.
fn wrap_blocks(p: &Paint, ui: &UiState, blocks: &[NoteBlock], width: i32) -> Vec<Line> {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let mut lines: Vec<Line> = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let (spans, kind, level, indent) = match block {
            NoteBlock::Heading(t) => (
                vec![NoteSpan {
                    text: t.clone(),
                    bold: true,
                    code: false,
                }],
                LineKind::Heading,
                0,
                0,
            ),
            NoteBlock::Section(t) => (
                vec![NoteSpan {
                    text: t.clone(),
                    bold: true,
                    code: false,
                }],
                LineKind::Section,
                0,
                0,
            ),
            NoteBlock::Bullet(spans, level) => (
                spans.clone(),
                LineKind::Bullet,
                *level,
                sc(16) + sc(14) * i32::from(*level),
            ),
            NoteBlock::Para(spans) => (spans.clone(), LineKind::Para, 0, 0),
        };
        let gap = if i == 0 {
            0
        } else if matches!(kind, LineKind::Heading | LineKind::Section) {
            sc(10)
        } else {
            sc(3)
        };
        let avail = (width - indent).max(sc(20));
        let wrapped = wrap_spans(p, &spans, kind, avail);
        for (j, pieces) in wrapped.into_iter().enumerate() {
            lines.push(Line {
                pieces,
                kind,
                gap_before: if j == 0 { gap } else { 0 },
                level,
            });
        }
    }
    lines
}

fn wrap_spans(
    p: &Paint,
    spans: &[NoteSpan],
    kind: LineKind,
    avail: i32,
) -> Vec<Vec<(String, bool, bool)>> {
    // Flatten to words with their style; spaces ride with the
    // word before them so measured widths stay exact. The
    // measuring font is line_font, the drawing font.
    let mut words: Vec<(String, bool, bool)> = Vec::new();
    for span in spans {
        let mut cur = String::new();
        for ch in span.text.chars() {
            cur.push(ch);
            if ch == ' ' {
                words.push((std::mem::take(&mut cur), span.bold, span.code));
            }
        }
        if !cur.is_empty() {
            words.push((cur, span.bold, span.code));
        }
    }
    let mut lines: Vec<Vec<(String, bool, bool)>> = Vec::new();
    let mut line: Vec<(String, bool, bool)> = Vec::new();
    let mut line_w = 0i32;
    for (word, bold, code) in words {
        let f = line_font(p, kind, bold, code);
        let mut rest = word.as_str();
        loop {
            let w = p.text_width(rest, f);
            if line_w + w <= avail || line.is_empty() && w <= avail {
                if !rest.is_empty() {
                    line.push((rest.to_string(), bold, code));
                    line_w += w;
                }
                break;
            }
            if line.is_empty() {
                // One word wider than the line: hard-break it.
                // Measure forward and stop at the first
                // overflow: shrinking from the whole suffix
                // re-measured it per character, so one long
                // unbroken token (notes cap at 12,000 chars)
                // hung the dialog superlinearly.
                let mut cut = 0;
                for (i, ch) in rest.char_indices() {
                    let end = i + ch.len_utf8();
                    if p.text_width(&rest[..end], f) > avail {
                        break;
                    }
                    cut = end;
                }
                if cut == 0 {
                    break;
                }
                line.push((rest[..cut].to_string(), bold, code));
                lines.push(std::mem::take(&mut line));
                line_w = 0;
                rest = &rest[cut..];
                if rest.is_empty() {
                    break;
                }
                continue;
            }
            lines.push(std::mem::take(&mut line));
            line_w = 0;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}
