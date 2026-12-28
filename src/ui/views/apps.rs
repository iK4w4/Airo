//! The Apps list: one row per app, fixed slots for every number,
//! virtual drawing so a thousand rows cost the same as ten.
//! Rows hold still while the pointer is over the list.

use windows_sys::Win32::UI::WindowsAndMessaging::HICON;

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::core::settings::{Mode, SortKey};
use crate::model::{AppRow, Snapshot};

use super::super::chrome::{self, button, heading, BtnStyle};
use super::super::paint::Paint;
use super::super::state::{Act, ListStop, UiState};
use super::super::theme;

pub fn draw(
    p: &Paint,
    ui: &mut UiState,
    snap: &Snapshot,
    body: Rect,
    icons: &dyn Fn(&str) -> HICON,
) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let rate = chrome::engine_ok(snap);
    let cols = layout::apps_cols(body, s, rate);
    let rh = layout::row_height(s);

    // Filter by name, full path, or the state line's word, so
    // "blocked" / "limited" / "schedule" list just the apps a
    // rule holds.
    let q = ui.search().to_lowercase();
    let mut rows: Vec<&AppRow> = snap
        .apps
        .iter()
        .filter(|a| {
            fmt::contains_lower(&a.name, &q)
                || fmt::contains_lower(&a.path, &q)
                || fmt::app_state_matches(
                    a.blocked,
                    a.mode,
                    a.scheduled == Some(a.mode),
                    a.running,
                    snap.focus && snap.protected.as_deref() == Some(a.path.as_str()),
                    a.focus_share.is_some(),
                    !rate && a.mode != Mode::Free,
                    a.blocked && (snap.filter_error.is_some() || !a.block_live),
                    &q,
                )
        })
        .collect();
    rows.sort_by(|a, b| AppRow::order(a, b, ui.sort, ui.sort_desc));

    // Column headings.
    let hh = sc(layout::LIST_HEAD_H);
    let hr = Rect::new(body.x, body.y, body.w, hh);
    let at_head = |r: Rect| Rect::new(r.x, hr.y, r.w, hh);
    heading(
        p,
        ui,
        at_head(Rect::new(
            cols.icon.x,
            0,
            cols.name.right() - cols.icon.x,
            0,
        )),
        fmt::APP_HEADINGS[0].0,
        fmt::APP_HEADINGS[0].1,
        Some(SortKey::Name),
        false,
    );
    // The rate headings widen leftward, right edge fixed:
    // the old rect (slot minus the unit slot) ellipsized
    // "DOWN \u{25be}" in a narrow slot even though the room
    // to its left was empty. The DOWN rect stops at the APP
    // heading's right edge instead of overlapping it.
    let down_head_x = (cols.down.x - sc(40)).max(cols.name.right());
    heading(
        p,
        ui,
        at_head(Rect::new(
            down_head_x,
            0,
            cols.down.right() - sc(40) - down_head_x,
            0,
        )),
        fmt::APP_HEADINGS[1].0,
        fmt::APP_HEADINGS[1].1,
        Some(SortKey::Down),
        true,
    );
    heading(
        p,
        ui,
        at_head(Rect::new(cols.up.x - sc(40), 0, cols.up.w, 0)),
        fmt::APP_HEADINGS[2].0,
        fmt::APP_HEADINGS[2].1,
        Some(SortKey::Up),
        true,
    );
    heading(
        p,
        ui,
        at_head(Rect::new(cols.session.x, 0, cols.session.w, 0)),
        fmt::APP_HEADINGS[3].0,
        fmt::APP_HEADINGS[3].1,
        Some(SortKey::Session),
        true,
    );
    heading(
        p,
        ui,
        at_head(cols.spark),
        fmt::APP_HEADINGS[4].0,
        fmt::APP_HEADINGS[4].1,
        Some(SortKey::Total),
        false,
    );
    p.line(
        body.x + sc(layout::PAD),
        hr.bottom() - 1,
        body.right() - sc(layout::PAD),
        hr.bottom() - 1,
        theme::BORDER,
    );

    let list = Rect::new(body.x, hr.bottom(), body.w, (body.h - hh).max(0));

    // Hold the order still under the pointer: rows that were on
    // screen keep their places; new apps join at the end.
    if ui.mouse_in(list) {
        if let Some(order) = &ui.frozen {
            crate::model::hold_order(&mut rows, order, |a| &a.path);
        }
    }
    crate::model::remember_order(&mut ui.frozen, &rows, |a| &a.path);

    if rows.is_empty() {
        if q.is_empty() {
            chrome::empty(
                p,
                ui,
                list,
                "No network activity yet",
                "Apps appear here as soon as they send or receive data.",
            );
        } else {
            chrome::empty(
                p,
                ui,
                list,
                &format!("No apps match \u{201c}{}\u{201d}", ui.search()),
                "Search matches app names, file paths and states like blocked or limited.",
            );
        }
        return;
    }

    let scroll = ui.scroll[0].clamp(0, layout::max_scroll(list.h, rh, rows.len()));
    ui.scroll[0] = scroll;
    // Every row's controls are recorded Tab stops, painted
    // or not, in reading order with their column, so Tab
    // follows focus below the fold and Up / Down land on
    // the same control one row over (see ListStop). The
    // System pseudo app has no controls and records none.
    for (i, a) in rows.iter().enumerate() {
        if !a.is_file() {
            continue;
        }
        let mut stops = vec![(0u8, Act::AppDetail(a.path.clone()))];
        if rate {
            stops.push((1, Act::Mode(a.path.clone(), Mode::Boost)));
            stops.push((2, Act::Mode(a.path.clone(), Mode::Limit)));
        }
        stops.push((3, Act::Block(a.path.clone())));
        stops.push((4, Act::AppMenu(a.path.clone())));
        for (col, act) in stops {
            ui.list_stops.push(ListStop {
                act,
                col,
                top: i as i32 * rh,
                h: rh,
                view_h: list.h,
                max_scroll: layout::max_scroll(list.h, rh, rows.len()),
                slot: 0,
            });
        }
    }
    ui.list_clip = Some(list);
    let (first, count) = layout::visible_range(list.h, rh, scroll, rows.len());
    let saved = p.save();
    p.clip(list);
    ui.clip = Some(list);
    for vi in 0..count {
        let i = first + vi;
        let rr = Rect::new(list.x, list.y + vi as i32 * rh - (scroll % rh), list.w, rh);
        if rr.bottom() <= list.y || rr.y >= list.bottom() {
            continue;
        }
        let protected = snap.focus && snap.protected.as_deref() == Some(rows[i].path.as_str());
        row(
            p,
            ui,
            rows[i],
            rr,
            &cols,
            icons,
            rate,
            protected,
            snap.filter_error.is_none(),
        );
    }
    ui.clip = None;
    p.restore(saved);
    chrome::scrollbar(p, ui, list, rows.len() as i32 * rh, scroll);
}

#[allow(clippy::too_many_arguments)]
fn row(
    p: &Paint,
    ui: &mut UiState,
    a: &AppRow,
    rr: Rect,
    cols: &layout::AppsCols,
    icons: &dyn Fn(&str) -> HICON,
    rate: bool,
    protected: bool,
    filter_ok: bool,
) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    // The row region ends at the more button, not at the
    // list edge: spanning the scrollbar gutter let the row
    // answer clicks and hover where the thumb is grabbed.
    let row_r = Rect::new(rr.x, rr.y, (cols.more.right() - rr.x).max(0), rr.h);
    // The row's own region comes first, so the buttons pushed
    // after it win the hit test; its index gives the hover.
    let idx = ui.next();
    let row_hover =
        ui.hovered(idx) || ui.mouse_in(row_r) && ui.hover.map(|h| h > idx).unwrap_or(false);
    // Whole row opens detail; buttons pushed later win the hit
    // test, right-click still gets the menu everywhere.
    if a.is_file() {
        ui.push_ctx(
            row_r,
            Act::AppDetail(a.path.clone()),
            Act::AppMenu(a.path.clone()),
        );
    } else {
        ui.push_ctx(row_r, Act::None, Act::AppMenu(a.path.clone()));
    }
    ui.tip(a.path.clone());
    if row_hover {
        p.round(
            Rect::new(
                rr.x + pad / 2,
                rr.y + sc(2),
                rr.w - pad - sc(6),
                rr.h - sc(4),
            ),
            sc(8),
            theme::SURFACE,
            None,
        );
    }
    let mid = rr.y + rr.h / 2;

    // Icon.
    // center_in, like the action buttons: halving mid and the
    // icon separately put the odd pixel above at 125%/175%,
    // a pixel below the buttons' center.
    let ir = cols.icon.center_in(rr, cols.icon.h);
    let h = icons(&a.path);
    if h.is_null() {
        p.round(ir, sc(5), theme::SURFACE_HI, None);
        let letter = a
            .name
            .chars()
            .next()
            .unwrap_or('?')
            .to_uppercase()
            .to_string();
        p.text_center(ir, &letter, p.fonts.small, theme::MUTED);
    } else {
        p.icon(ir, h);
    }

    // Name, plus one short state line only when there is a state.
    // The name area opens the detail panel; the row's own region
    // still answers right-click everywhere.
    let (state, state_color) = state_line(a, protected, rate, filter_ok);
    let name_color = if a.blocked || !a.running {
        theme::MUTED
    } else {
        theme::TEXT
    };
    let display = display_name(&a.name);
    if state.is_empty() {
        p.text(
            Rect::new(cols.name.x, rr.y, cols.name.w, rr.h),
            &display,
            p.fonts.text,
            name_color,
        );
    } else {
        p.text(
            Rect::new(cols.name.x, mid - sc(17), cols.name.w, sc(18)),
            &display,
            p.fonts.text,
            name_color,
        );
        p.text(
            Rect::new(cols.name.x, mid + sc(1), cols.name.w, sc(16)),
            &state,
            p.fonts.small,
            state_color,
        );
    }
    if a.is_file() {
        // The ring hugs the measured name-and-state block,
        // centered in the row, not the whole name column
        // over empty room. An ellipsized name rides whole
        // in the tip, on hover and on Tab alike.
        let nw = p
            .text_width(&display, p.fonts.text)
            .max(if state.is_empty() {
                0
            } else {
                p.text_width(&state, p.fonts.small)
            })
            .min(cols.name.w);
        let block_h = if state.is_empty() { sc(20) } else { sc(36) };
        let ring = Rect::new(cols.name.x, 0, nw, block_h).center_in(rr, block_h);
        ui.push_ring(
            Rect::new(cols.name.x, rr.y, cols.name.w, rr.h),
            Act::AppDetail(a.path.clone()),
            ring,
        );
        if let Some(r) = ui.regions.last_mut() {
            r.ctx = Some(Act::AppMenu(a.path.clone()));
        }
        if p.text_width(&display, p.fonts.text) > cols.name.w {
            ui.tip(format!(
                "{display} \u{2014} details: six-minute graph, schedule and actions. Right-click for more."
            ));
        } else {
            ui.tip("Details: six-minute graph, schedule and actions. Right-click for more.");
        }
    }

    // Rates: value right-aligned, unit in a fixed slot.
    let rate_slot = |r: Rect, bps: f64, unit_color| {
        let (v, u) = fmt::rate(bps);
        let uw = sc(36);
        let live = bps >= 1.0;
        p.text_right(
            Rect::new(r.x, rr.y, r.w - uw - sc(4), rr.h),
            &v,
            p.fonts.num,
            if live { theme::TEXT } else { theme::FAINT },
        );
        p.text(
            Rect::new(r.right() - uw, rr.y, uw, rr.h),
            u,
            p.fonts.small,
            if live { unit_color } else { theme::FAINT },
        );
    };
    rate_slot(cols.down, a.down, theme::DOWN_C);
    rate_slot(cols.up, a.up, theme::UP_C);
    if cols.session.w > 0 {
        let (v, u) = fmt::bytes(a.session_down + a.session_up);
        p.text_right(
            Rect::new(cols.session.x, rr.y, cols.session.w, rr.h),
            &format!("{v} {u}"),
            p.fonts.num,
            theme::MUTED,
        );
    }
    if cols.spark.w > 0 {
        spark(
            p,
            a,
            Rect::new(cols.spark.x, 0, cols.spark.w, sc(22)).center_in(rr, sc(22)),
        );
    }

    // Actions. The System pseudo app has none: it is not a file,
    // so the firewall and the engine cannot target it by path.
    let at = |r: Rect| r.center_in(rr, r.h);
    if !a.is_file() {
        return;
    }
    if rate {
        // A schedule-driven state gets the outline style and an
        // honest tip: the click toggles the manual rule, it does
        // not stop the schedule.
        let held = a.boost_held();
        let on = a.mode == Mode::Boost && !a.blocked;
        button(
            p,
            ui,
            at(cols.boost),
            "Boost",
            Act::Mode(a.path.clone(), Mode::Boost),
            if held {
                BtnStyle::OnSched
            } else if on {
                BtnStyle::On
            } else {
                BtnStyle::Ghost
            },
        );
        ui.tip(a.boost_tip().to_string());
        let sched_limit = a.scheduled == Some(Mode::Limit) && a.manual_mode != Mode::Limit;
        let on = a.mode == Mode::Limit && !a.blocked;
        let (v, u) = fmt::rate(a.limit_kb as f64 * 1000.0);
        button(
            p,
            ui,
            at(cols.limit),
            "Limit",
            Act::Mode(a.path.clone(), Mode::Limit),
            if sched_limit && !a.blocked {
                BtnStyle::OnSched
            } else if on {
                BtnStyle::On
            } else {
                BtnStyle::Ghost
            },
        );
        ui.tip(if sched_limit {
            format!("Limited to {v} {u} each way by a schedule. Click to also set a manual Limit; edit the schedule to stop it.")
        } else if on {
            format!("Limited to {v} {u} each way. Click to remove.")
        } else {
            format!("Cap this app at {v} {u} each way. Its own rate lives in the app detail (click the name).")
        });
    }
    button(
        p,
        ui,
        at(cols.block),
        if a.blocked { "Blocked" } else { "Block" },
        Act::Block(a.path.clone()),
        if a.blocked {
            BtnStyle::OnBad
        } else {
            BtnStyle::Ghost
        },
    );
    ui.tip(if a.blocked && !a.block_live {
        "Block is saved but Windows has not accepted the filter yet. Airo keeps retrying. Click to cancel the rule."
    } else if a.blocked {
        "Blocked by the Windows firewall, even after a restart. Click to allow."
    } else {
        "Cut this app off the network with the Windows firewall"
    });
    button(
        p,
        ui,
        at(cols.more),
        "\u{22ef}",
        Act::AppMenu(a.path.clone()),
        BtnStyle::Ghost,
    );
    ui.tip("More: connections, file location, copy path, end process");
}

/// "chrome.exe" reads as "chrome": the extension adds nothing.
fn display_name(name: &str) -> String {
    match name.len().checked_sub(4) {
        Some(cut)
            if name.is_char_boundary(cut)
                && name[cut..].eq_ignore_ascii_case(".exe")
                && cut > 0 =>
        {
            name[..cut].to_string()
        }
        _ => name.to_string(),
    }
}

fn state_line(
    a: &AppRow,
    protected: bool,
    rate: bool,
    filter_ok: bool,
) -> (String, windows_sys::Win32::Foundation::COLORREF) {
    if !a.is_file() {
        return ("Windows kernel traffic".into(), theme::FAINT);
    }
    if a.blocked {
        // Never claim a block that is not being enforced: the
        // rule is saved, the firewall is not applying it.
        if !filter_ok || !a.block_live {
            return (
                "Block saved \u{b7} not enforced yet, retrying".into(),
                theme::WARN,
            );
        }
        return ("Blocked from the network".into(), theme::BAD);
    }
    if !rate && a.mode != Mode::Free {
        let what = if a.mode == Mode::Boost {
            "Boost"
        } else {
            "Limit"
        };
        return (
            format!("{what} paused \u{b7} rate controls are off"),
            theme::WARN,
        );
    }
    match a.mode {
        Mode::Boost => {
            if a.scheduled == Some(Mode::Boost) {
                (
                    "Boosted by a schedule \u{b7} sent first".into(),
                    theme::ACCENT_SOFT,
                )
            } else if a.autoboosted {
                (
                    "Boosted by auto-boost \u{b7} sent first".into(),
                    theme::ACCENT_SOFT,
                )
            } else {
                ("Boosted \u{b7} sent first".into(), theme::ACCENT_SOFT)
            }
        }
        Mode::Limit => {
            let (v, u) = fmt::rate(a.limit_kb as f64 * 1000.0);
            if a.scheduled == Some(Mode::Limit) {
                (
                    format!("Limited to {v} {u} each way by a schedule"),
                    theme::ACCENT_SOFT,
                )
            } else {
                (format!("Limited to {v} {u} each way"), theme::ACCENT_SOFT)
            }
        }
        Mode::Free => {
            if protected {
                ("Protected by Focus".into(), theme::ACCENT_SOFT)
            } else if let Some(share) = a.focus_share {
                let (v, u) = fmt::rate(share as f64);
                (format!("Focus share \u{b7} {v} {u}"), theme::MUTED)
            } else if !a.running {
                ("Closed".into(), theme::FAINT)
            } else {
                (String::new(), theme::FAINT)
            }
        }
    }
}

/// The row's mini graph: the last 24 seconds of total speed,
/// scaled to its own peak, as a soft area under a line.
fn spark(p: &Paint, a: &AppRow, r: Rect) {
    let h = a.hist();
    if h.len() < 2 || r.w < 8 {
        return;
    }
    let max = h.iter().cloned().fold(0.0f32, f32::max);
    let base = r.bottom() - 1;
    if max < 1.0 {
        p.line(r.x, base, r.right(), base, theme::BORDER);
        return;
    }
    let n = h.len();
    let step = (r.w - 1) as f32 / (crate::model::HIST_LEN as f32 - 1.0);
    let x0 = r.right() - 1 - ((n - 1) as f32 * step) as i32;
    let pts: Vec<(i32, i32)> = h
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = x0 + (i as f32 * step) as i32;
            let y = base - ((v / max).min(1.0) * (r.h - 2) as f32) as i32;
            (x, y)
        })
        .collect();
    let c = if a.mode == Mode::Boost {
        theme::ACCENT_SOFT
    } else if a.down >= a.up {
        theme::DOWN_C
    } else {
        theme::UP_C
    };
    let mut area = pts.clone();
    area.push((pts[pts.len() - 1].0, base));
    area.push((pts[0].0, base));
    p.area_aa(&area, c, 40);
    p.polyline_aa(&pts, c, 1.5);
}

#[cfg(test)]
mod tests {
    use super::display_name;

    #[test]
    fn strips_exe_only() {
        assert_eq!(display_name("chrome.exe"), "chrome");
        assert_eq!(display_name("Steam.EXE"), "Steam");
        assert_eq!(display_name("svchost"), "svchost");
        assert_eq!(display_name(".exe"), ".exe");
    }
}
