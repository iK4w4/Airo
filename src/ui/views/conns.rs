//! Connections: where each app is talking, names first. The
//! toolbar's search filters by app, name, address, protocol or state;
//! clicking an app narrows the list to that app.

use crate::core::fmt;
use crate::core::layout::{self, Rect};
use crate::model::{ConnRow, Snapshot};

use super::super::chrome;
use super::super::paint::Paint;
use super::super::state::{Act, ListStop, UiState};
use super::super::theme;

pub fn draw(p: &Paint, ui: &mut UiState, snap: &Snapshot, body: Rect) {
    let s = ui.scale;
    let sc = |v: i32| (v as f32 * s).round() as i32;
    let pad = sc(layout::PAD);
    let rh = layout::conn_row_height(s);
    let cols = layout::conn_cols(body, s);

    // Headings explain themselves in plain words, on hover
    // and on Tab alike, like the Latency tiles. The ring
    // hugs the measured label, not the whole column.
    let hh = sc(layout::LIST_HEAD_H);
    let y = body.y;
    let head_cols = [
        (cols.app, false),
        (cols.remote, false),
        (cols.proto, false),
        (cols.age, true),
    ];
    for (hi, ((col, right), (label, tip))) in
        head_cols.into_iter().zip(fmt::CONN_HEADINGS).enumerate()
    {
        let r = Rect::new(col.x, y, col.w, hh);
        if right {
            p.text_right(r, label, p.fonts.small, theme::FAINT);
        } else {
            p.text(r, label, p.fonts.small, theme::FAINT);
        }
        let tw = p.text_width(label, p.fonts.small).min(r.w);
        let ring =
            Rect::new(if right { r.right() - tw } else { r.x }, 0, tw, sc(16)).center_in(r, sc(16));
        ui.push_ring(
            r,
            Act::Info(
                [
                    "conn-heading-0",
                    "conn-heading-1",
                    "conn-heading-2",
                    "conn-heading-3",
                ][hi],
            ),
            ring,
        );
        ui.tip(tip);
    }
    p.line(
        body.x + pad,
        y + hh - 1,
        body.right() - pad,
        y + hh - 1,
        theme::BORDER,
    );

    let list = Rect::new(body.x, y + hh, body.w, (body.h - hh).max(0));
    let q = ui.search().to_lowercase();
    let rows: Vec<&ConnRow> = snap
        .conns
        .iter()
        .filter(|c| {
            ui.conn_filter
                .as_ref()
                .map(|f| *f == c.path)
                .unwrap_or(true)
        })
        .filter(|c| {
            q.is_empty()
                || fmt::contains_lower(&c.app, &q)
                || fmt::addr_matches(&c.remote_ip, c.remote_port, &q)
                || c.remote_name
                    .as_ref()
                    .map(|n| fmt::contains_lower(n, &q))
                    .unwrap_or(false)
                || fmt::proto_matches(c.proto, c.state, &q)
        })
        .collect();
    ui.conn_rows = rows
        .iter()
        .map(|c| {
            (
                c.path.clone(),
                c.remote_ip.clone(),
                c.remote_name.clone(),
                c.remote_port,
            )
        })
        .collect();

    if rows.is_empty() {
        if !q.is_empty() {
            chrome::empty(
                p,
                ui,
                list,
                &format!("No connections match \u{201c}{}\u{201d}", ui.search()),
                "Search matches app names, host names, addresses, protocols and states.",
            );
        } else if ui.conn_filter.is_some() {
            chrome::empty(
                p,
                ui,
                list,
                "This app has no open connections",
                "Clear the filter to see every app.",
            );
        } else {
            chrome::empty(
                p,
                ui,
                list,
                "No open connections",
                fmt::CONNECTIONS_EMPTY_HINT,
            );
        }
        return;
    }

    let scroll = ui.scroll[1].clamp(0, layout::max_scroll(list.h, rh, rows.len()));
    ui.scroll[1] = scroll;
    // Every row is a recorded Tab stop, painted or not, so
    // Tab follows focus below the fold (see ListStop).
    // With a filter on, the app names are not controls and
    // record no stops, like their regions.
    if ui.conn_filter.is_none() {
        ui.list_clip = Some(list);
        for (i, c) in rows.iter().enumerate() {
            ui.list_stops.push(ListStop {
                act: Act::ConnFilter(c.path.clone(), c.remote_ip.clone(), c.remote_port),
                col: 0,
                top: i as i32 * rh,
                h: rh,
                view_h: list.h,
                max_scroll: layout::max_scroll(list.h, rh, rows.len()),
                slot: 1,
            });
        }
    }
    let (first, count) = layout::visible_range(list.h, rh, scroll, rows.len());
    let saved = p.save();
    p.clip(list);
    ui.clip = Some(list);
    for vi in 0..count {
        let i = first + vi;
        let c = rows[i];
        let rr = Rect::new(list.x, list.y + vi as i32 * rh - (scroll % rh), list.w, rh);
        if rr.bottom() <= list.y || rr.y >= list.bottom() {
            continue;
        }
        let idx = ui.next();
        // The row region ends at the age column's right
        // edge, like Usage rows end before their gutter:
        // right-clicking the scrollbar gutter must not
        // open this row's menu.
        let region = Rect::new(rr.x, rr.y, (cols.age.right() - rr.x).max(0), rh);
        let hov =
            ui.hovered(idx) || ui.mouse_in(region) && ui.hover.map(|h| h > idx).unwrap_or(false);
        ui.push_ctx(region, Act::None, Act::ConnMenu(i));
        if hov {
            p.round(
                Rect::new(
                    rr.x + pad / 2,
                    rr.y + sc(2),
                    rr.w - pad - sc(6),
                    rr.h - sc(4),
                ),
                sc(7),
                theme::SURFACE,
                None,
            );
        }

        // App: click to show only this app.
        let ar = Rect::new(cols.app.x, rr.y, cols.app.w, rh);
        let aidx = ui.next();
        let app_hov = ui.conn_filter.is_none() && ui.hovered(aidx);
        let name = c
            .app
            .get(..c.app.len().saturating_sub(4))
            .filter(|_| c.app.len() > 4 && c.app.to_lowercase().ends_with(".exe"))
            .unwrap_or(&c.app);
        p.text(
            ar,
            name,
            p.fonts.text,
            if app_hov {
                theme::ACCENT_SOFT
            } else {
                theme::TEXT
            },
        );
        if ui.conn_filter.is_none() {
            // The ring hugs the measured name, centered in
            // the row, not the whole app column; the tip
            // names the click and carries a long name whole.
            let nw = p.text_width(name, p.fonts.text).min(ar.w);
            let ring = Rect::new(ar.x, 0, nw, sc(20)).center_in(ar, sc(20));
            ui.push_ring(
                ar,
                Act::ConnFilter(c.path.clone(), c.remote_ip.clone(), c.remote_port),
                ring,
            );
            if let Some(r) = ui.regions.last_mut() {
                r.ctx = Some(Act::ConnMenu(i));
            }
            ui.tip(format!("Show only {name}"));
        }

        // Remote: the host name when known, then the address.
        let addr = if c.remote_ip.contains(':') {
            format!("[{}]:{}", c.remote_ip, c.remote_port)
        } else {
            format!("{}:{}", c.remote_ip, c.remote_port)
        };
        match &c.remote_name {
            Some(n) => {
                // The address is reserved first, measured in
                // its own font, and the host name shrinks
                // into what is left: a long name used to eat
                // the whole column and the address vanished
                // with no way to see it. The address itself
                // only ellipsizes when it alone is wider
                // than the column.
                let addr_w = p.text_width(&addr, p.fonts.small);
                let host_w = (cols.remote.w - sc(10) - addr_w).max(0);
                let nw = p.text_width(n, p.fonts.text).min(host_w);
                if nw > 0 {
                    p.text(
                        Rect::new(cols.remote.x, rr.y, nw, rh),
                        n,
                        p.fonts.text,
                        theme::TEXT,
                    );
                }
                let addr_x = if nw > 0 {
                    cols.remote.x + nw + sc(10)
                } else {
                    cols.remote.x
                };
                p.text(
                    Rect::new(addr_x, rr.y, (cols.remote.right() - addr_x).max(0), rh),
                    &addr,
                    p.fonts.small,
                    theme::FAINT,
                );
            }
            None => p.text(
                Rect::new(cols.remote.x, rr.y, cols.remote.w, rh),
                &addr,
                p.fonts.num,
                theme::MUTED,
            ),
        }
        // A long host name ellipsizes in its column: the
        // whole remote rides as the hover tip, and the
        // right-click menu still answers here.
        ui.push_ctx(
            Rect::new(cols.remote.x, rr.y, cols.remote.w, rh),
            Act::None,
            Act::ConnMenu(i),
        );
        ui.tip(match &c.remote_name {
            Some(n) => format!("{n} \u{b7} {addr}"),
            None => addr.clone(),
        });
        let proto = if c.state.is_empty() || c.state == "Established" {
            c.proto.to_string()
        } else {
            format!("{} \u{b7} {}", c.proto, c.state)
        };
        p.text(
            Rect::new(cols.proto.x, rr.y, cols.proto.w, rh),
            &proto,
            p.fonts.small,
            theme::MUTED,
        );
        p.text_right(
            Rect::new(cols.age.x, rr.y, cols.age.w, rh),
            &fmt::age(c.age_secs),
            p.fonts.num,
            theme::FAINT,
        );
    }
    ui.clip = None;
    p.restore(saved);
    chrome::scrollbar(p, ui, list, rows.len() as i32 * rh, scroll);
}
