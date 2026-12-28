//! Window chrome and shared controls: the header (wordmark,
//! tabs, live totals), the toolbar (search, Focus, limit), the
//! status bar, banners, buttons, switches and the scrollbar.

use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::Graphics::Gdi::HFONT;

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::settings::Mode;
use crate::core::textedit::TextEdit;
use crate::model::{EngineState, Snapshot};

use super::paint::{Paint, GITHUB_PATH, TELEGRAM_PATH};
use super::state::{centered_dot, scrollbar_grab, Act, FieldHit, FieldKind, Tab, UiState, TABS};
use super::theme;

pub const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

fn sc(ui: &UiState, v: i32) -> i32 {
    (v as f32 * ui.scale).round() as i32
}

pub fn engine_ok(snap: &Snapshot) -> bool {
    !matches!(snap.engine, EngineState::Unavailable(_))
}

/// Draw one single-line field's text inside `text_r`: the
/// visible window scrolled to the caret (never ellipsized
/// blind), the selection highlighted and the caret drawn
/// while the field has the keyboard and the blink phase
/// is on. Returns the painted geometry for click/drag
/// caret placement. `scroll` is the window hint, updated
/// to the window actually shown. The caller draws any
/// placeholder first; an empty field is just its caret.
#[allow(clippy::too_many_arguments)]
pub fn draw_field(
    p: &Paint,
    scale: f32,
    caret_on: bool,
    kind: FieldKind,
    text_r: Rect,
    edit: &TextEdit,
    scroll: &mut usize,
    font: HFONT,
    color: COLORREF,
    focused: bool,
    right_align: bool,
) -> FieldHit {
    let sc = |v: i32| (v as f32 * scale).round() as i32;
    let measure = |s: &str| p.text_width(s, font);
    let (start, end) = edit.visible_range(*scroll, text_r.w, measure);
    *scroll = start;
    let visible = &edit.text()[start..end];
    let vis_w = measure(visible);
    let origin_x = if right_align {
        text_r.right() - vis_w
    } else {
        text_r.x
    };
    let mut bounds: Vec<(usize, i32)> = visible
        .char_indices()
        .map(|(i, _)| (start + i, measure(&visible[..i])))
        .collect();
    bounds.push((end, vis_w));
    let x_of = |pos: usize| origin_x + measure(&edit.text()[start..pos.clamp(start, end)]);
    let saved = p.save();
    p.clip(text_r);
    if focused && edit.has_selection() {
        let (lo, hi) = edit.selection();
        let x1 = x_of(lo);
        let x2 = x_of(hi);
        if x2 > x1 {
            p.fill(
                Rect::new(x1, text_r.y + sc(4), x2 - x1, (text_r.h - sc(8)).max(0)),
                theme::ACCENT_BG,
            );
        }
    }
    if !visible.is_empty() {
        // Width past the measured text so DrawText never
        // ellipsizes the window that was chosen to fit;
        // the clip keeps it inside the field.
        p.text(
            Rect::new(origin_x, text_r.y, vis_w + sc(4), text_r.h),
            visible,
            font,
            color,
        );
    }
    if focused && caret_on {
        let caret_w = sc(1).max(1);
        let cx = x_of(edit.caret()).clamp(text_r.x, (text_r.right() - caret_w).max(text_r.x));
        p.fill(
            Rect::new(cx, text_r.y + sc(8), caret_w, (text_r.h - sc(16)).max(0)),
            theme::ACCENT_SOFT,
        );
    }
    p.restore(saved);
    FieldHit {
        kind,
        origin_x,
        bounds,
    }
}

/// Header: wordmark, the view tabs, and live totals at right.
pub fn header(
    p: &Paint,
    ui: &mut UiState,
    snap: &Snapshot,
    r: Rect,
    update_badge_tip: Option<&str>,
) {
    p.fill(r, theme::BG);
    let pad = sc(ui, 20);
    // Wordmark.
    let word_w = p.text_width("Airo", p.fonts.word);
    p.text(
        Rect::new(r.x + pad, r.y, word_w + sc(ui, 4), r.h),
        "Airo",
        p.fonts.word,
        theme::TEXT,
    );
    p.dot(
        r.x + pad + word_w + sc(ui, 4),
        r.y + r.h / 2 + sc(ui, 5),
        sc(ui, 3),
        theme::ACCENT,
    );

    // Menu button, far right.
    let mb = sc(ui, 32);
    let mr = Rect::new(r.right() - pad - mb, r.y + (r.h - mb) / 2, mb, mb);
    let midx = ui.next();
    if ui.hovered(midx) {
        p.round(mr, sc(ui, 7), theme::SURFACE_HI, None);
    }
    p.text_center(
        mr,
        "\u{22ef}",
        p.fonts.title,
        if ui.hovered(midx) {
            theme::TEXT
        } else {
            theme::MUTED
        },
    );
    if update_badge_tip.is_some() {
        // A waiting update: one quiet dot on the menu button,
        // inset from its top-right corner so it clears the
        // hover round-rect's corner instead of sitting flush
        // on it. It never moves the button or the tabs; the
        // banner and menu say more.
        let d = sc(ui, 7);
        let inset = sc(ui, 3);
        p.dot_rect(
            Rect::new(mr.right() - inset - d, mr.y + inset, d, d),
            theme::ACCENT,
        );
    }
    ui.push(mr, Act::AppMenuMain);
    ui.tip(match update_badge_tip {
        Some(tip) => tip.to_string(),
        None => "Settings, remove all rules, quit".to_string(),
    });

    // Tabs are navigation: they never vanish. Measure them
    // first; their padding shrinks in a narrow window, and the
    // live totals (information, also on the rows) yield before
    // a tab does.
    let tabs_x = r.x + pad + word_w + sc(ui, 28);
    let label_ws: Vec<i32> = TABS
        .iter()
        .map(|(_, label)| p.text_width(label, p.fonts.strong))
        .collect();
    let labels_w: i32 = label_ws.iter().sum();
    let slot = sc(ui, 52);
    let unit_w = sc(ui, 38);
    let arrow_w = sc(ui, 14);
    let group = arrow_w + slot + sc(ui, 4) + unit_w;
    let up_x = mr.x - sc(ui, 16) - group;
    let down_x = up_x - sc(ui, 14) - group;
    let show_totals = tabs_x + labels_w + sc(ui, 6) * TABS.len() as i32 <= down_x - sc(ui, 16);
    let limit = if show_totals {
        down_x - sc(ui, 16)
    } else {
        mr.x - sc(ui, 16)
    };
    // Exact widths, never past the limit: at 200% on a
    // 1024px work area the labels alone can be wider than
    // the room, and a minimum pad pushed the last tab into
    // the menu button. Tabs shrink (labels ellipsize)
    // instead; totals already yielded above.
    let tab_ws = layout::tab_widths(&label_ws, limit - tabs_x, sc(ui, 18));

    // Live totals: fixed slots so digits never shift.
    if show_totals {
        let mid = r.y + r.h / 2;
        let lh = sc(ui, 24);
        for (x, bps, arrow, color) in [
            (down_x, snap.total_down, "\u{2193}", theme::DOWN_C),
            (up_x, snap.total_up, "\u{2191}", theme::UP_C),
        ] {
            let (v, u) = fmt::rate(bps);
            p.text_center(
                Rect::new(x, mid - lh / 2, arrow_w, lh),
                arrow,
                p.fonts.strong,
                color,
            );
            p.text_right(
                Rect::new(x + arrow_w, mid - lh / 2, slot, lh),
                &v,
                p.fonts.num_big,
                theme::TEXT,
            );
            p.text(
                Rect::new(
                    x + arrow_w + slot + sc(ui, 4),
                    mid - lh / 2 + sc(ui, 2),
                    unit_w,
                    lh,
                ),
                u,
                p.fonts.small,
                theme::MUTED,
            );
        }
    }

    // The header's bottom border goes down before the tabs:
    // drawn after them, it painted over the active tab's
    // underline bottom pixel.
    p.line(
        r.x,
        r.bottom() - 1,
        r.right(),
        r.bottom() - 1,
        theme::BORDER,
    );

    // Tabs: text with an accent underline on the active one.
    let mut x = tabs_x;
    for (((tab, label), label_w), tw) in TABS.iter().zip(label_ws.iter()).zip(tab_ws.iter()) {
        let tw = *tw;
        let tr = Rect::new(x, r.y, tw, r.h);
        let active = ui.tab == *tab;
        let idx = ui.next();
        let hov = ui.hovered(idx);
        let color = if active {
            theme::TEXT
        } else if hov {
            theme::ACCENT_SOFT
        } else {
            theme::MUTED
        };
        p.text_center(
            tr,
            label,
            if active { p.fonts.strong } else { p.fonts.text },
            color,
        );
        if active {
            // The underline hugs the label, centered in the
            // tab: exact at the usual pad, and inside the tab
            // when the tabs had to shrink.
            let lw = (*label_w).min((tw - sc(ui, 4)).max(0));
            p.round(
                Rect::new(tr.x + (tw - lw) / 2, r.bottom() - sc(ui, 3), lw, sc(ui, 3)),
                sc(ui, 1),
                theme::ACCENT,
                None,
            );
        }
        // The ring hugs the label inside the tab, inset from
        // the header's top and bottom edges, instead of
        // running around the whole tab over its label edges.
        // The whole tab still clicks.
        let rw = (*label_w).min((tw - sc(ui, 4)).max(0));
        let ring = Rect::new(
            tr.x + (tw - rw) / 2,
            r.y + sc(ui, 8),
            rw,
            (r.h - sc(ui, 16)).max(0),
        );
        ui.push_ring(tr, Act::Tab(*tab), ring);
        ui.tip(match tab {
            Tab::Apps => "Apps using the network (Ctrl+1)",
            Tab::Conns => "Who each app is talking to (Ctrl+2)",
            Tab::Latency => "Ping, jitter and loss right now (Ctrl+3)",
            Tab::Boost => "Reversible Windows tweaks for games (Ctrl+4)",
            Tab::Usage => "Bytes per day and per app, last 31 days (Ctrl+5)",
            Tab::Diag => "Self-check and a report you can copy (Ctrl+6)",
        });
        x += tw;
    }
}

/// Toolbar: the search box at left; on Apps, the Focus switch
/// and the shared limit rate at right; on Connections, the app
/// filter chip.
pub fn toolbar(p: &Paint, ui: &mut UiState, snap: &Snapshot, r: Rect) {
    p.fill(r, theme::BG);
    let pad = sc(ui, 20);
    let bh = sc(ui, 32);
    let by = r.y + (r.h - bh) / 2;
    // The Focus switch and Limit field stay on Apps even
    // when the rate engine is unavailable: Focus is a
    // setting the user must still see and be able to turn
    // off, and the Limit value is kept for when the engine
    // returns. Both draw dimmed then, in the same rects, so
    // the toolbar geometry never shifts; the banner says
    // why rate controls are off.
    let dim = !engine_ok(snap);

    // Right cluster first (Apps): its width bounds the search box.
    let mut right = r.right() - pad;
    if ui.tab == Tab::Apps {
        // Limit: [ 100 KB/s ▾ ]
        let field_w = sc(ui, 112);
        let field = Rect::new(right - field_w, by, field_w, bh);
        right = field.x;
        let editing = ui.rate_edit.is_some() && !dim;
        let idx = ui.next();
        let hov = ui.hovered(idx) && !dim;
        p.round(
            field,
            sc(ui, 7),
            theme::SURFACE,
            Some(if editing {
                theme::ACCENT
            } else if hov {
                theme::BORDER_HI
            } else {
                theme::BORDER
            }),
        );
        let arrow_w = sc(ui, 26);
        let value_r = Rect::new(field.x, field.y, field.w - arrow_w, field.h);
        let unit_w = sc(ui, 34);
        // Right-aligned in its slot, caret and selection
        // included while editing; the displayed value when
        // not editing is a throwaway edit at its end.
        let mut rate_scroll = ui.rate_edit.as_ref().map(|e| e.scroll()).unwrap_or(0);
        let shown;
        let rate_edit = match &ui.rate_edit {
            Some(e) => e,
            None => {
                shown = TextEdit::from(snap.limit_kb.to_string());
                &shown
            }
        };
        let rate_hit = draw_field(
            p,
            ui.scale,
            ui.caret_on,
            FieldKind::Rate,
            Rect::new(
                value_r.x,
                value_r.y,
                value_r.w - unit_w - sc(ui, 4),
                value_r.h,
            ),
            rate_edit,
            &mut rate_scroll,
            p.fonts.num,
            if dim { theme::FAINT } else { theme::TEXT },
            editing,
            true,
        );
        if let Some(e) = &mut ui.rate_edit {
            e.set_scroll(rate_scroll);
        }
        if !dim {
            ui.field_hits.push(rate_hit);
        }
        p.text(
            Rect::new(value_r.right() - unit_w, value_r.y, unit_w, value_r.h),
            "KB/s",
            p.fonts.small,
            if dim { theme::FAINT } else { theme::MUTED },
        );
        if dim {
            // Inert while the engine is off: the value stays
            // readable, the click does nothing, and the tip
            // says why instead of inviting a type-in.
            ui.push(value_r, Act::Info("rate-off"));
            ui.tip("Rate controls are off right now; the banner above says why. This rate is kept for when they return.");
        } else {
            ui.push(value_r, Act::RateEdit);
            ui.tip(format!(
                "{} KB/s = {} Mbps \u{2014} the rate Limit uses per app, each way, and the budget Focus gives background apps. Click to type.",
                snap.limit_kb,
                fmt::mbps_str(snap.limit_kb)
            ));
        }
        let ar = Rect::new(field.right() - arrow_w, field.y, arrow_w, field.h);
        let aidx = ui.next();
        p.line(
            ar.x,
            field.y + sc(ui, 7),
            ar.x,
            field.bottom() - sc(ui, 7),
            theme::BORDER,
        );
        p.text_center(
            ar,
            "\u{25be}",
            p.fonts.small,
            if dim {
                theme::FAINT
            } else if ui.hovered(aidx) {
                theme::TEXT
            } else {
                theme::MUTED
            },
        );
        if dim {
            ui.push(ar, Act::Info("rate-presets-off"));
            ui.tip("Rate controls are off right now; the banner above says why.");
        } else {
            ui.push(ar, Act::RatePresets);
            ui.tip("Presets");
        }
        let lw = p.text_width("Limit", p.fonts.text);
        right -= sc(ui, 8) + lw;
        p.text(
            Rect::new(right, by, lw, bh),
            "Limit",
            p.fonts.text,
            if dim { theme::FAINT } else { theme::MUTED },
        );

        // Focus switch: dimmed with the engine off, but
        // still a live setting — the click toggles it either
        // way, so it can be turned off while it cannot run.
        right -= sc(ui, 24);
        let fw = p.text_width("Focus", p.fonts.text) + sc(ui, 8) + sc(ui, 36);
        let fr = Rect::new(right - fw, by, fw, bh);
        switch_labeled_dim(p, ui, fr, "Focus", snap.focus, Act::Focus, dim);
        ui.tip("Keep one app fast while every other app shares the Limit rate: Boosted apps are protected, and only when nothing is Boosted is the app in front protected.");
        right = fr.x;
    }

    // Profile chip, when profiles exist: one click applies one.
    let mut left = r.x + pad;
    if !snap.profiles.is_empty() {
        let label = if snap.active_profile.is_empty() {
            "Profile".to_string()
        } else {
            snap.active_profile.clone()
        };
        let pw = p.text_width(&label, p.fonts.small) + sc(ui, 34);
        // A long profile name ellipsizes in its chip: the
        // chip yields before the search box starves. When
        // the cap cannot hold even a stub chip, the chip
        // hides instead of forcing sc(48) past the cap and
        // starving the search anyway.
        let cap = layout::profile_chip_cap(right, left, ui.scale);
        if cap >= sc(ui, 48) {
            let pr = Rect::new(left, by, pw.min(cap), bh);
            let pi = ui.next();
            p.round(
                pr,
                sc(ui, 7),
                theme::SURFACE,
                Some(if ui.hovered(pi) {
                    theme::BORDER_HI
                } else {
                    theme::BORDER
                }),
            );
            // Label stops before the arrow: w - sc(26) ran
            // under it, so a clamped name ellipsized into the
            // arrow glyph.
            p.text(
                Rect::new(pr.x + sc(ui, 10), pr.y, (pr.w - sc(ui, 36)).max(0), pr.h),
                &label,
                p.fonts.small,
                theme::TEXT,
            );
            p.text_center(
                Rect::new(pr.right() - sc(ui, 22), pr.y, sc(ui, 18), pr.h),
                "\u{25be}",
                p.fonts.small,
                theme::MUTED,
            );
            ui.push(pr, Act::ProfileMenu);
            ui.tip("Apply a saved profile of rules, or save the current rules as one");
            left = pr.right() + sc(ui, 10);
        }
    }

    // Search box.
    let avail = right - sc(ui, 24) - left;
    // With a Connections filter on, the search yields room
    // for its chip: at 200% in a clamped window the chip
    // used to hide outright, leaving Esc as the only way
    // to clear a filter the empty state told the user to
    // clear. The search keeps at least half its room.
    let reserve = if ui.tab == Tab::Conns && ui.conn_filter.is_some() {
        sc(ui, 132).min((avail / 2).max(0))
    } else {
        0
    };
    // Never wider than the room: the old 160 minimum
    // painted over the Focus switch beside a long chip.
    let bw = layout::search_width(avail - reserve, ui.scale);
    let br = Rect::new(left, by, bw, bh);
    let focused = ui.search_focus;
    let idx = ui.next();
    let hov = ui.hovered(idx);
    p.round(
        br,
        sc(ui, 7),
        theme::SURFACE,
        Some(if focused {
            theme::ACCENT
        } else if hov {
            theme::BORDER_HI
        } else {
            theme::BORDER
        }),
    );
    // A tiny box (long profile chip, narrow window) drops
    // the magnifier and the clear \u{2715}: at bw < sc(58)
    // they painted over each other and past the box edge,
    // and the text rect went negative.
    let roomy = bw >= sc(ui, 58);
    if roomy {
        // Magnifier: a ring and a handle.
        let mx = br.x + sc(ui, 15);
        let my = br.y + br.h / 2;
        p.dot(mx, my, sc(ui, 5), theme::FAINT);
        p.dot(mx, my, sc(ui, 4), theme::SURFACE);
        p.line(
            mx + sc(ui, 3),
            my + sc(ui, 3),
            mx + sc(ui, 7),
            my + sc(ui, 7),
            theme::FAINT,
        );
    }
    let text_r = if roomy {
        Rect::new(br.x + sc(ui, 30), br.y, br.w - sc(ui, 58), br.h)
    } else {
        Rect::new(br.x + sc(ui, 8), br.y, (br.w - sc(ui, 16)).max(0), br.h)
    };
    let q_empty = ui.search().is_empty();
    let hint = if ui.tab == Tab::Conns {
        "Search app, name or address"
    } else {
        "Search apps"
    };
    if q_empty {
        p.text(text_r, hint, p.fonts.text, theme::FAINT);
    }
    // The window follows the caret, so a long query edits
    // at any position without typing blind past the edge.
    let ti = ui.tab_index();
    let mut search_scroll = ui.search[ti].scroll();
    let search_hit = draw_field(
        p,
        ui.scale,
        ui.caret_on,
        FieldKind::Search,
        text_r,
        &ui.search[ti],
        &mut search_scroll,
        p.fonts.text,
        theme::TEXT,
        focused,
        false,
    );
    ui.search[ti].set_scroll(search_scroll);
    ui.field_hits.push(search_hit);
    let q = ui.search().to_string();
    ui.push(br, Act::SearchFocus);
    ui.tip("Type anywhere to search (Ctrl+F). Esc clears.");
    if roomy && !q.is_empty() {
        let xr = Rect::new(br.right() - sc(ui, 28), br.y, sc(ui, 28), br.h);
        let xi = ui.next();
        p.text_center(
            xr,
            "\u{2715}",
            p.fonts.small,
            if ui.hovered(xi) {
                theme::TEXT
            } else {
                theme::FAINT
            },
        );
        ui.push(xr, Act::SearchClear);
        ui.tip("Clear search");
    }

    // Connections: the per-app filter chip beside the search.
    let mut after = br.right() + sc(ui, 12);
    if ui.tab == Tab::Conns {
        if let Some(path) = ui.conn_filter.clone() {
            let name = snap
                .apps
                .iter()
                .find(|a| a.path == path)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| path.rsplit('\\').next().unwrap_or(&path).to_string());
            let label = format!("Only {name}");
            let ch = sc(ui, 26);
            let room = (right - after).max(0);
            let w = (p.text_width(&label, p.fonts.small) + sc(ui, 40))
                .min(room)
                .max(sc(ui, 64).min(room));
            if w >= sc(ui, 64) {
                let chip = Rect::new(after, r.y + (r.h - ch) / 2, w, ch);
                // (ch + 1) / 2 so an odd-height chip at
                // 125%/175% is a true pill, like the switch.
                p.round(chip, (ch + 1) / 2, theme::ACCENT_BG, None);
                p.text(
                    Rect::new(chip.x + sc(ui, 12), chip.y, chip.w - sc(ui, 34), chip.h),
                    &label,
                    p.fonts.small,
                    theme::ACCENT_SOFT,
                );
                let xr = Rect::new(chip.right() - sc(ui, 26), chip.y, sc(ui, 22), chip.h);
                p.text_center(xr, "\u{2715}", p.fonts.small, theme::ACCENT_SOFT);
                ui.push(chip, Act::ConnFilterClear);
                ui.tip("Clear the app filter");
                after = chip.right() + sc(ui, 12);
            }
        }
    }

    // Live count, when it fits.
    let count = if ui.tab == Tab::Conns {
        plural(snap.conns.len(), "connection", "connections")
    } else {
        let ruled = snap
            .apps
            .iter()
            .filter(|a| a.blocked || a.mode != crate::core::settings::Mode::Free)
            .count();
        let base = plural(snap.apps.len(), "app", "apps");
        if ruled > 0 {
            format!("{base} \u{b7} {ruled} with rules")
        } else {
            base
        }
    };
    let cw = p.text_width(&count, p.fonts.small);
    if after + cw <= right - sc(ui, 12) {
        p.text(
            Rect::new(after, by, cw + 2, bh),
            &count,
            p.fonts.small,
            theme::FAINT,
        );
    }
}

pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Status bar: engine state and what Focus is doing at left,
/// session totals and credits at right.
pub fn status(p: &Paint, ui: &mut UiState, snap: &Snapshot, r: Rect) {
    p.fill(r, theme::SURFACE);
    p.line(r.x, r.y, r.right(), r.y, theme::BORDER);
    let pad = sc(ui, 20);

    // Right: version, then the two glyphs, then the session.
    let vw = p.text_width(VERSION, p.fonts.small) + 2;
    let mut x = r.right() - pad - vw;
    p.text(
        Rect::new(x, r.y, vw, r.h),
        VERSION,
        p.fonts.small,
        theme::FAINT,
    );
    let gs = sc(ui, 20);
    let gy = r.y + (r.h - gs) / 2;
    for (path, act) in [(GITHUB_PATH, Act::Github), (TELEGRAM_PATH, Act::Telegram)] {
        x -= sc(ui, 8) + gs;
        let gr = Rect::new(x, gy, gs, gs);
        let idx = ui.next();
        p.glyph(
            gr,
            path,
            sc(ui, 14),
            if ui.hovered(idx) {
                theme::ACCENT_SOFT
            } else {
                theme::FAINT
            },
        );
        let tip = if act == Act::Github {
            "Source code on GitHub"
        } else {
            "Telegram"
        };
        ui.push(gr, act);
        ui.tip(tip);
    }
    let (dv, du) = fmt::bytes(snap.session_down);
    let (uv, uu) = fmt::bytes(snap.session_up);
    let session = format!("Session  \u{2193} {dv} {du}   \u{2191} {uv} {uu}");
    let sw = p.text_width(&session, p.fonts.small) + 2;
    x -= sc(ui, 20) + sw;
    let session_x = x;

    // Left: one status line.
    let (word, color, tip): (String, COLORREF, &str) = match &snap.engine {
        EngineState::Unavailable(_) => (
            "Rate controls off".into(),
            theme::WARN,
            "Boost and Limit cannot work right now; the banner above says why. Block, Kill and speeds still work, and your rules are kept.",
        ),
        _ if !snap.schedules_active.is_empty() => {
            let (n, mode) = &snap.schedules_active[0];
            let what = if *mode == Mode::Boost {
                "boosted"
            } else {
                "limited"
            };
            let extra = if snap.schedules_active.len() > 1 {
                format!(" +{}", snap.schedules_active.len() - 1)
            } else {
                String::new()
            };
            (
                format!("Schedule: {n} {what}{extra}"),
                theme::ACCENT_SOFT,
                fmt::STATUS_SCHEDULE_TIP,
            )
        }
        _ if snap.focus => {
            let protecting = snap
                .protected
                .as_ref()
                .and_then(|p| snap.apps.iter().find(|a| &a.path == p))
                .map(|a| a.name.clone());
            let (v, u) = fmt::rate(snap.limit_kb as f64 * 1000.0 * snap.latency.guard_mult as f64);
            match protecting {
                Some(n) => (
                    format!("Focus on {n} \u{b7} others share {v} {u}"),
                    theme::ACCENT_SOFT,
                    fmt::STATUS_FOCUS_TIP,
                ),
                None => (
                    format!("Focus on \u{b7} background apps share {v} {u}"),
                    theme::ACCENT_SOFT,
                    fmt::STATUS_FOCUS_TIP,
                ),
            }
        }
        EngineState::Running => (
            "Rate engine running".into(),
            theme::GOOD,
            fmt::STATUS_RUNNING_TIP,
        ),
        EngineState::Idle => ("Ready".into(), theme::GOOD, fmt::STATUS_READY_TIP),
    };
    // Bounding rect centered in the bar: center-plus-radius
    // sat half a pixel high in the odd-height bar at 175%.
    p.dot_rect(centered_dot(r, r.x + pad, sc(ui, 6)), color);
    let lw = (session_x - sc(ui, 16) - (r.x + pad + sc(ui, 14))).max(0);
    // The status word explains itself in plain words, on
    // hover and on Tab alike: an informational stop whose
    // ring hugs the dot and the measured word, not the
    // whole stretch of bar the hover region spans.
    let word_w = p.text_width(&word, p.fonts.small).min(lw);
    ui.push_ring(
        Rect::new(r.x + pad, r.y, lw + sc(ui, 14), r.h),
        Act::Info("status"),
        Rect::new(r.x + pad, 0, sc(ui, 14) + word_w, sc(ui, 16)).center_in(r, sc(ui, 16)),
    );
    ui.tip(tip);
    p.text(
        Rect::new(r.x + pad + sc(ui, 14), r.y, lw, r.h),
        &word,
        p.fonts.small,
        theme::MUTED,
    );
    if session_x > r.x + pad + sc(ui, 160) {
        ui.push_ring(
            Rect::new(session_x, r.y, sw, r.h),
            Act::Info("session"),
            Rect::new(session_x, 0, sw, sc(ui, 16)).center_in(r, sc(ui, 16)),
        );
        ui.tip(fmt::STATUS_SESSION_TIP);
        p.text(
            Rect::new(session_x, r.y, sw, r.h),
            &session,
            p.fonts.small,
            theme::FAINT,
        );
    }
}

/// Banner (read-only folder, engine trouble, lost events): a
/// tinted strip whose message wraps instead of ellipsizing
/// into unreadability at narrow widths. The caller sizes
/// the strip with banner_height and reserves dismiss space
/// through right_pad. The height follows the wrapped line
/// count, capped at four lines; past the cap the strip
/// ellipsizes and the full message rides as a tooltip, the
/// same pattern the update dialog uses.
fn banner_lines(p: &Paint, text_w: i32, msg: &str) -> (i32, i32) {
    // One real line height, measured the way the wrap is;
    // the probe width is wide enough never to wrap itself.
    let line_h = p.text_wrap_height(4096, "Ag", p.fonts.small).max(1);
    let measured = p.text_wrap_height(text_w.max(1), msg, p.fonts.small);
    let lines = (measured + line_h - 1) / line_h;
    (lines, line_h)
}

pub fn banner_height(p: &Paint, ui: &UiState, w: i32, msg: &str, right_pad: i32) -> i32 {
    let text_w = w - sc(ui, 40) - sc(ui, 36) - right_pad;
    let (lines, line_h) = banner_lines(p, text_w, msg);
    // One and two lines keep their exact old heights; each
    // further line adds one measured line height, to four.
    match lines {
        0 | 1 => p.fonts.s(44),
        2 => p.fonts.s(64),
        n => p.fonts.s(64) + (n.min(4) - 2) * line_h,
    }
}

pub fn banner(p: &Paint, ui: &mut UiState, r: Rect, msg: &str, color: COLORREF, right_pad: i32) {
    let inner = Rect::new(
        r.x + sc(ui, 20),
        r.y + sc(ui, 6),
        r.w - sc(ui, 40),
        r.h - sc(ui, 12),
    );
    p.round(inner, sc(ui, 7), theme::SURFACE, Some(theme::BORDER));
    // Centered as a bounding rect, like the status dot: the
    // two-line banner's inner height is odd at 125%.
    p.dot_rect(centered_dot(inner, inner.x + sc(ui, 11), sc(ui, 6)), color);
    let text_r = Rect::new(
        inner.x + sc(ui, 26),
        inner.y,
        inner.w - sc(ui, 36) - right_pad,
        inner.h,
    );
    p.text_wrap_mid(text_r, msg, p.fonts.small, theme::TEXT);
    // Past four lines the strip ellipsizes: the whole
    // message is one hover — or one Tab — away, as an
    // informational stop. Controls the caller pushes after
    // (dismiss, open) still win their corners.
    let (lines, _) = banner_lines(p, text_r.w, msg);
    if lines > 4 {
        ui.push(text_r, Act::Info("banner"));
        ui.tip(msg.to_string());
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum BtnStyle {
    /// Quiet until hovered; the default state of a row action.
    Ghost,
    /// The state is on (Boost, Limit).
    On,
    /// A blocking state is on (Block).
    OnBad,
    /// On, but a schedule is driving it, not the user's hand:
    /// accent outline, no fill, so it never reads as a manual
    /// rule the click can simply stop.
    OnSched,
    /// The click would do nothing yet (an invalid form, an
    /// unarmed confirm): quiet text, no hover brighten, so
    /// it never reads as live. The region still pushes, so
    /// focus, Enter and the tooltip behave as before.
    Disabled,
}

pub fn button(p: &Paint, ui: &mut UiState, r: Rect, label: &str, act: Act, style: BtnStyle) {
    if r.w <= 0 {
        // Still push an (empty) region: the caller's next
        // ui.tip() attaches to the last region pushed, and a
        // skipped push made it land on the wrong control.
        ui.push(Rect::default(), Act::None);
        return;
    }
    let idx = ui.next();
    let hov = ui.hovered(idx);
    let rad = sc(ui, 7);
    let (fill, border, text) = match style {
        BtnStyle::On => (
            theme::ACCENT_BG,
            if hov {
                theme::ACCENT_SOFT
            } else {
                theme::ACCENT
            },
            theme::ACCENT_SOFT,
        ),
        BtnStyle::OnBad => (
            theme::BAD_BG,
            theme::BAD,
            if hov { theme::TEXT } else { theme::BAD },
        ),
        BtnStyle::OnSched => (theme::SURFACE, theme::ACCENT, theme::ACCENT_SOFT),
        BtnStyle::Ghost => {
            if hov {
                (theme::SURFACE_HI, theme::BORDER_HI, theme::TEXT)
            } else {
                (theme::SURFACE, theme::BORDER, theme::MUTED)
            }
        }
        // FAINT on SURFACE is 5.17:1, still readable, and
        // hover changes nothing: the button is inert.
        BtnStyle::Disabled => (theme::SURFACE, theme::BORDER, theme::FAINT),
    };
    p.round(r, rad, fill, Some(border));
    p.text_center(r, label, p.fonts.small, text);
    ui.push(r, act);
}

/// A switch with its label to the left; the whole rect clicks.
pub fn switch_labeled(p: &Paint, ui: &mut UiState, r: Rect, label: &str, on: bool, act: Act) {
    switch_labeled_dim(p, ui, r, label, on, act, false);
}

/// The same switch dimmed: the setting cannot run right
/// now, but its state stays readable and the click still
/// toggles it. The label and the off knob go quiet; an on
/// track keeps its accent so on never reads as off.
fn switch_labeled_dim(
    p: &Paint,
    ui: &mut UiState,
    r: Rect,
    label: &str,
    on: bool,
    act: Act,
    dim: bool,
) {
    let idx = ui.next();
    let hov = ui.hovered(idx);
    let sw = sc(ui, 36);
    let sh = sc(ui, 20);
    let sr = Rect::new(r.right() - sw, r.y + (r.h - sh) / 2, sw, sh);
    draw_switch_dim(p, ui, sr, on, hov, dim);
    if !label.is_empty() {
        p.text(
            Rect::new(r.x, r.y, (r.w - sw - sc(ui, 8)).max(0), r.h),
            label,
            p.fonts.text,
            if dim {
                theme::FAINT
            } else if on || hov {
                theme::TEXT
            } else {
                theme::MUTED
            },
        );
    }
    // The whole labeled rect clicks; the ring hugs the
    // switch itself, not the label beside it.
    ui.push_ring(r, act, sr);
}

pub fn draw_switch(p: &Paint, ui: &UiState, sr: Rect, on: bool, hov: bool) {
    draw_switch_dim(p, ui, sr, on, hov, false);
}

fn draw_switch_dim(p: &Paint, ui: &UiState, sr: Rect, on: bool, hov: bool, dim: bool) {
    let (fill, knob) = if on {
        (theme::ACCENT, theme::TEXT)
    } else if hov {
        (theme::BORDER_HI, theme::TEXT)
    } else if dim {
        (theme::BORDER, theme::FAINT)
    } else {
        (theme::BORDER, theme::MUTED)
    };
    // (h + 1) / 2, not h / 2: at 125%/175% the track is
    // odd-height, and halving dropped the odd pixel so the
    // ends were not true semicircles. The round path clamps
    // the radius to h / 2 exactly.
    p.round(sr, (sr.h + 1) / 2, fill, None);
    p.dot_rect(layout::switch_knob(sr, sc(ui, 3), on), knob);
}

/// Scrollbar thumb for a virtual list; drawn only when the
/// content is taller than the viewport.
pub fn scrollbar(p: &Paint, ui: &mut UiState, list: Rect, total_h: i32, scroll: i32) {
    if total_h <= list.h || list.h <= 0 {
        ui.scrollbar = None;
        return;
    }
    // The track lives in the gutter every view reserves at
    // its right edge; content never runs under the thumb.
    let track = Rect::new(
        list.right() - sc(ui, 10),
        list.y + sc(ui, 2),
        sc(ui, 6),
        list.h - sc(ui, 4),
    );
    // Proportional to the visible share of the content,
    // like the update notes thumb: track.h * list.h /
    // total_h. Squaring the track instead made the thumb
    // too short whenever the track was shorter than the
    // viewport. Rounded, not truncated, so the thumb and
    // its travel land on the nearest pixel.
    let thumb_h = ((track.h as f32 * list.h as f32 / total_h as f32).round() as i32)
        .clamp(sc(ui, 36).min(track.h), track.h);
    let max_s = (total_h - list.h).max(1);
    let ty = track.y + ((scroll as f32 / max_s as f32) * (track.h - thumb_h) as f32).round() as i32;
    let thumb = Rect::new(track.x, ty, track.w, thumb_h);
    // The grab strip and the hot zone are the same rect,
    // clamped to the gutter: neither reaches into the rows.
    let grab = scrollbar_grab(track, list, ui.scale);
    let hot = ui.drag_scroll.is_some() || ui.mouse_in(grab);
    // (w + 1) / 2: the track is odd-width at 175%, and
    // halving dropped the odd pixel off the pill ends.
    p.round(track, (track.w + 1) / 2, theme::SURFACE, None);
    p.round(
        thumb,
        (track.w + 1) / 2,
        // FAINT idle, not BORDER_HI: that was 1.68:1 on the
        // track and read as part of it.
        if hot { theme::MUTED } else { theme::FAINT },
        None,
    );
    ui.scrollbar = Some((track, thumb, grab, total_h, list.h, ui.tab_index()));
}

/// A centered empty-state message with an optional hint below.
pub fn empty(p: &Paint, ui: &UiState, r: Rect, msg: &str, hint: &str) {
    let lh = sc(ui, 22);
    let block_h = if hint.is_empty() {
        lh
    } else {
        lh * 2 + sc(ui, 4)
    };
    let cy = r.y + (r.h - block_h) / 2;
    p.text_center(
        Rect::new(r.x, cy, r.w, lh),
        msg,
        p.fonts.title,
        theme::MUTED,
    );
    if !hint.is_empty() {
        p.text_center(
            Rect::new(r.x + sc(ui, 20), cy + lh + sc(ui, 4), r.w - sc(ui, 40), lh),
            hint,
            p.fonts.small,
            theme::FAINT,
        );
    }
}

/// A sortable column heading; the active one carries an arrow.
pub fn heading(
    p: &Paint,
    ui: &mut UiState,
    r: Rect,
    label: &str,
    tip: &str,
    key: Option<crate::core::settings::SortKey>,
    right: bool,
) {
    if r.w <= 0 {
        ui.push(Rect::default(), Act::None);
        return;
    }
    let active = key.map(|k| k == ui.sort).unwrap_or(false);
    let text = if active {
        format!(
            "{label} {}",
            if ui.sort_desc { "\u{25be}" } else { "\u{25b4}" }
        )
    } else {
        label.to_string()
    };
    let idx = ui.next();
    let hov = key.is_some() && ui.hovered(idx);
    let color = if active {
        theme::MUTED
    } else if hov {
        theme::TEXT
    } else {
        theme::FAINT
    };
    if right {
        p.text_right(r, &text, p.fonts.small, color);
    } else {
        p.text(r, &text, p.fonts.small, color);
    }
    if let Some(k) = key {
        // The ring hugs the measured heading text, centered
        // in the band: the clickable rect is wider than the
        // words (the rate headings widen leftward into empty
        // room), and a ring around the empty room read as a
        // ring around nothing.
        let tw = p.text_width(&text, p.fonts.small).min(r.w);
        let ring = Rect::new(if right { r.right() - tw } else { r.x }, 0, tw, sc(ui, 16))
            .center_in(r, sc(ui, 16));
        ui.push_ring(r, Act::Sort(k), ring);
        ui.tip(format!("{tip} Click to sort; click again to reverse."));
    }
}

/// The tooltip bubble, drawn last, near the pointer and inside
/// the window.
pub fn tooltip(p: &Paint, ui: &UiState, client: Rect) {
    let Some((text, anchor)) = ui.active_tip() else {
        return;
    };
    // The wrap width is the bubble width: wrapping at the
    // usual cap and clamping the bubble afterwards
    // ellipsized every line in a clamped window at high
    // zoom (see layout::tip_max_w).
    let max_w = layout::tip_max_w(client.w, ui.scale);
    let pad = sc(ui, 10);
    let lh = sc(ui, 17);
    // Greedy word wrap.
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let trial = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && p.text_width(&trial, p.fonts.small) > max_w - pad * 2 {
            lines.push(std::mem::replace(&mut cur, word.to_string()));
        } else {
            cur = trial;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    // A single spaceless word wider than the bubble (a long
    // path) is hard-broken at the same width.
    let mut broken: Vec<String> = Vec::new();
    for line in lines {
        let mut rest = line.as_str();
        while p.text_width(rest, p.fonts.small) > max_w - pad * 2 && !rest.is_empty() {
            let mut cut = rest.len();
            while cut > 0 && p.text_width(&rest[..cut], p.fonts.small) > max_w - pad * 2 {
                cut = rest[..cut]
                    .char_indices()
                    .last()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
            }
            if cut == 0 {
                break;
            }
            broken.push(rest[..cut].to_string());
            rest = &rest[cut..];
        }
        if !rest.is_empty() {
            broken.push(rest.to_string());
        }
    }
    let mut lines = broken;
    // The bubble never exceeds the client area: a long tip
    // (an ellipsized banner's full text, a long path) in a
    // clamped window at high zoom wrapped to more lines
    // than the window is tall and painted its tail past
    // the bottom edge. Cap the lines to the room, with an
    // ellipsis saying the rest exists, and cap the width
    // to the client even under tip_max_w's floor.
    let pad = pad.min((client.h / 4).max(0));
    let max_lines = ((client.h - sc(ui, 8) - pad) / lh.max(1)).max(1) as usize;
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            last.push('\u{2026}');
        }
    }
    // Symmetric margins: the +2 guard against a tight
    // measure is split, one pixel each side, instead of
    // all landing on the left (right pad read pad - 2).
    let w = (lines
        .iter()
        .map(|l| p.text_width(l, p.fonts.small))
        .max()
        .unwrap_or(0)
        + pad * 2
        + 2)
    .min(max_w)
    .min((client.w - sc(ui, 8)).max(0));
    let h = (lines.len() as i32 * lh + pad).min((client.h - sc(ui, 8)).max(0));
    let text_top = (h - lines.len() as i32 * lh) / 2;
    let r = layout::tip_rect(client, anchor, w, h, ui.scale);
    p.round(r, sc(ui, 6), theme::SURFACE_HI, Some(theme::BORDER_HI));
    for (i, l) in lines.iter().enumerate() {
        p.text(
            Rect::new(
                r.x + pad + 1,
                r.y + text_top + i as i32 * lh,
                (w - pad * 2 - 2).max(0),
                lh,
            ),
            l,
            p.fonts.small,
            theme::TEXT,
        );
    }
}
