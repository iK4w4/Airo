//! UI geometry, computed once per paint. Pure arithmetic:
//! every element has a fixed slot, numbers never push layout.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    /// The overlap of two boxes (empty when they don't touch).
    /// Hit regions for scrolled rows/cards are pushed through
    /// this against the visible list area: painting is clipped,
    /// and now clicking is too — a half-scrolled row must not
    /// answer clicks in the band above the list.
    pub fn intersect(&self, o: Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }
    /// The same box, vertically centered in `row` at height `h`.
    pub fn center_in(&self, row: Rect, h: i32) -> Rect {
        Rect::new(self.x, row.y + (row.h - h) / 2, self.w, h)
    }
    /// This box shrunk to `content_h` and vertically centered
    /// in itself. Content at least as tall as the box (or a
    /// failed measure, 0) keeps the whole box, so wrapped
    /// text ellipsizes in place instead of shifting up.
    pub fn vcentered(&self, content_h: i32) -> Rect {
        if content_h <= 0 || content_h >= self.h {
            return *self;
        }
        Rect::new(self.x, self.y + (self.h - content_h) / 2, self.w, content_h)
    }
}

/// Where a menu opened from the keyboard appears: the
/// focused control's bottom-left corner, the current
/// selection's location WM_CONTEXTMENU asks for when the
/// keyboard (not the mouse) asked for the menu.
pub fn menu_anchor(r: Rect) -> (i32, i32) {
    (r.x, r.bottom())
}

/// The title strip that must stay grabbable: at least this
/// much of it, width-wise, on some monitor's work area.
pub const TITLE_STRIP_MIN_W: i32 = 160;
/// And the window's top this-many pixels, whole, inside
/// that work area — a title bar sliced by the top edge or
/// parked under the taskbar cannot be grabbed at all.
pub const TITLE_STRIP_H: i32 = 32;

/// Whether the window counts as on-screen: some work area
/// holds at least TITLE_STRIP_MIN_W of its width and its
/// whole top strip. Anything less and the user may have no
/// title bar to drag and no close button to click — the
/// window is stranded, however alive the process is.
pub fn title_strip_visible(win: Rect, works: &[Rect]) -> bool {
    if win.w <= 0 || win.h <= 0 {
        return false;
    }
    let strip_h = TITLE_STRIP_H.min(win.h);
    works.iter().any(|work| {
        work.w > 0
            && work.h > 0
            && win.intersect(*work).w >= TITLE_STRIP_MIN_W
            && win.y >= work.y
            && win.y + strip_h <= work.bottom()
    })
}

/// Whether a MAXIMIZED window counts as on-screen. Its rect
/// overhangs the work area by the frame border on every
/// side (that is how Windows reports a maximized window),
/// so the normal criterion — top strip wholly inside —
/// judged every maximized window off-screen and un-maximized
/// it on show, tray click, display and DPI changes. A
/// maximized window is home while its title strip still
/// intersects some work area by a grabbable width; only a
/// strip that intersects nothing (its monitor is gone) is
/// stranded and earns the restore-and-clamp rescue.
pub fn maximized_on_screen(win: Rect, works: &[Rect]) -> bool {
    if win.w <= 0 || win.h <= 0 {
        return false;
    }
    let strip = Rect::new(win.x, win.y, win.w, TITLE_STRIP_H.min(win.h));
    works.iter().any(|work| {
        let hit = strip.intersect(*work);
        work.w > 0 && work.h > 0 && hit.w >= TITLE_STRIP_MIN_W && hit.h > 0
    })
}

/// A window of `w`x`h` centred in a work area, shrunk to
/// the work area when it is larger. Startup placement:
/// explicit and centred, never CW_USEDEFAULT, whose origin
/// Windows picks without promising it is on any screen the
/// user can still see.
pub fn centered_window_rect(w: i32, h: i32, work: Rect) -> Rect {
    let w = w.min(work.w).max(0);
    let h = h.min(work.h).max(0);
    Rect::new(work.x + (work.w - w) / 2, work.y + (work.h - h) / 2, w, h)
}

/// Rescue a window rect against the monitors' work areas
/// (nearest/primary first — ties go to the earlier entry).
/// Fully inside one work area: unchanged. Spanning two or
/// more with a grabbable title strip: unchanged, that is
/// the user stretching it across screens on purpose.
/// Partially off: clamped inside the work area it overlaps
/// most. Oversized for that work area: shrunk to it.
/// Fully off every work area: centred in the nearest one.
/// No work areas, or a degenerate window: unchanged, there
/// is nothing sane to clamp against.
pub fn clamp_window_rect(win: Rect, works: &[Rect]) -> Rect {
    if win.w <= 0 || win.h <= 0 || works.iter().all(|w| w.w <= 0 || w.h <= 0) {
        return win;
    }
    let inside = |work: &Rect| {
        win.x >= work.x
            && win.y >= work.y
            && win.right() <= work.right()
            && win.bottom() <= work.bottom()
    };
    if works.iter().any(inside) {
        return win;
    }
    let overlaps: Vec<&Rect> = works
        .iter()
        .filter(|work| {
            let i = win.intersect(**work);
            i.w > 0 && i.h > 0
        })
        .collect();
    if overlaps.len() >= 2 && title_strip_visible(win, works) {
        return win;
    }
    let target = if overlaps.is_empty() {
        // Fully off: the nearest work area to the window's
        // centre, so a window lost past a side monitor comes
        // back on that monitor, not always the primary.
        let (cx, cy) = (
            i64::from(win.x) + i64::from(win.w) / 2,
            i64::from(win.y) + i64::from(win.h) / 2,
        );
        works
            .iter()
            .filter(|w| w.w > 0 && w.h > 0)
            .min_by_key(|work| {
                let dx = (i64::from(work.x) - cx)
                    .max(cx - i64::from(work.right()))
                    .max(0);
                let dy = (i64::from(work.y) - cy)
                    .max(cy - i64::from(work.bottom()))
                    .max(0);
                dx * dx + dy * dy
            })
            .copied()
    } else {
        // Partially off: the work area holding most of it.
        // Strictly-greater keeps the earliest on a tie (the
        // caller orders nearest/primary first); max_by_key
        // would hand the tie to the last entry instead.
        let mut best: Option<(i64, Rect)> = None;
        for work in &overlaps {
            let i = win.intersect(**work);
            let area = i64::from(i.w) * i64::from(i.h);
            if best.is_none_or(|(a, _)| area > a) {
                best = Some((area, **work));
            }
        }
        best.map(|(_, work)| work)
    };
    let Some(work) = target else {
        return win;
    };
    if overlaps.is_empty() {
        return centered_window_rect(win.w, win.h, work);
    }
    let w = win.w.min(work.w);
    let h = win.h.min(work.h);
    Rect::new(
        win.x.clamp(work.x, work.right() - w),
        win.y.clamp(work.y, work.bottom() - h),
        w,
        h,
    )
}

/// The standard Windows context-menu keys: the applications
/// (Menu) key, or Shift+F10. Plain F10 is menu-bar
/// activation and Alt+F10 is not a context menu either.
pub fn is_context_menu_key(vk: u32, shift: bool) -> bool {
    vk == 0x5D || (vk == 0x79 && shift)
}

/// Keys a dialog answers itself, the standard Windows set:
/// Tab / Shift+Tab move through its controls, Enter / Space
/// press the focused one. Esc is the caller's (it closes the
/// dialog), and a Ctrl chord is not a dialog key — Ctrl+Tab
/// switching views behind an open dialog would strand it.
/// Everything else (arrows, letters, F-keys) stays inert
/// while the dialog is up, so the list behind it never moves.
pub fn is_dialog_key(vk: u32, ctrl: bool) -> bool {
    !ctrl && matches!(vk, 0x09 | 0x0D | 0x20)
}

/// Whether this key-down may press the focused control.
/// Holding Enter or Space autorepeats WM_KEYDOWN (bit 30 of
/// lParam set: the key was already down), and a switch
/// pressed on every repeat flips back and forth for as long
/// as the key is held — one hold, one press, like a real
/// Windows button. Tab and the scroll keys keep repeating:
/// holding them to move is the point.
pub fn may_press(vk: u32, repeat: bool) -> bool {
    !(repeat && matches!(vk, 0x0D | 0x20))
}

/// One Tab step through `count` focusable controls. `cur`
/// is where the focused control sits in that list, resolved
/// by identity — rows reorder, so a bare index could step
/// from the wrong app. None means nothing is focused, or
/// the focused control is not on screen right now (scrolled
/// off, filtered out): its identity is kept, so scrolling
/// back restores the ring where it was, and a Tab pressed
/// meanwhile starts from the first control (the last, with
/// Shift) instead of from a stale position. Both ends wrap,
/// the standard Windows cycle.
pub fn tab_step(count: usize, cur: Option<usize>, back: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match cur.filter(|&c| c < count) {
        Some(c) if back => (c + count - 1) % count,
        Some(c) => (c + 1) % count,
        None if back => count - 1,
        None => 0,
    })
}

/// Which input a tooltip answers to. A tip shows when focus
/// moves to its control just as it does on hover, so each
/// side reports how long it has rested on a control that has
/// a tip (None: no such control, or the focus ring is hidden
/// because the mouse is the input in use). The side that
/// started resting later is the input in use and wins
/// outright: a pointer parked on a control must not keep its
/// tip up while the user Tabs elsewhere, and a fresh Tab
/// hides the old tip until the new one has rested as long.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TipSource {
    Pointer,
    Keyboard,
}

pub fn tip_source(
    pointer_rest_ms: Option<u64>,
    keyboard_rest_ms: Option<u64>,
    delay_ms: u64,
) -> Option<TipSource> {
    let (source, rest) = match (pointer_rest_ms, keyboard_rest_ms) {
        (Some(p), Some(k)) if k < p => (TipSource::Keyboard, k),
        (Some(p), _) => (TipSource::Pointer, p),
        (None, Some(k)) => (TipSource::Keyboard, k),
        (None, None) => return None,
    };
    (rest >= delay_ms).then_some(source)
}

/// What a paste may put into a single-line editor: the first
/// line only, control characters dropped (a typed Tab or
/// Enter would leave the editor, so a pasted one must not
/// smuggle text past them), at most `room` characters. The
/// rate box takes digits only, so "1,000 KB/s" pastes as
/// the rate it names.
pub fn pasted_text(clip: &str, room: usize, digits_only: bool) -> String {
    clip.lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .filter(|c| !digits_only || c.is_ascii_digit())
        .take(room)
        .collect()
}

/// Ctrl+Backspace in a single-line editor: delete the word
/// before the caret (always at the end here), the standard
/// Windows text-box gesture. Trailing spaces go with the
/// word they follow; a run of punctuation is its own word,
/// so "foo.bar" loses "bar", then ".", then "foo". The
/// space before the word stays, ready for the next word.
pub fn delete_previous_word(text: &mut String) {
    let trimmed = text.trim_end_matches(|c: char| c.is_whitespace());
    let Some(last) = trimmed.chars().next_back() else {
        text.clear();
        return;
    };
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let keep = trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| word(*c) != word(last))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    text.truncate(keep);
}

pub const HEADER_H: i32 = 56;
pub const TOOLBAR_H: i32 = 52;
pub const STATUS_H: i32 = 30;
pub const ROW_H: i32 = 48;
pub const CONN_ROW_H: i32 = 36;
pub const LIST_HEAD_H: i32 = 28;
pub const PAD: i32 = 20;

/// Smallest window the layout is designed for, logical px.
pub const MIN_W: i32 = 760;
pub const MIN_H: i32 = 500;

fn sc(v: i32, s: f32) -> i32 {
    (v as f32 * s).round() as i32
}

#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub header: Rect,
    pub toolbar: Rect,
    pub body: Rect,
    pub status: Rect,
}

/// Vertical frame. `toolbar` is zero-height on views without one.
pub fn frame(w: i32, h: i32, s: f32, toolbar: bool) -> Frame {
    let header = Rect::new(0, 0, w, sc(HEADER_H, s));
    let tb = if toolbar { sc(TOOLBAR_H, s) } else { 0 };
    let toolbar = Rect::new(0, header.bottom(), w, tb);
    let sh = sc(STATUS_H, s);
    let status = Rect::new(0, (h - sh).max(toolbar.bottom()), w, sh);
    let body = Rect::new(0, toolbar.bottom(), w, (status.y - toolbar.bottom()).max(0));
    Frame {
        header,
        toolbar,
        body,
        status,
    }
}

/// Column slots for the Apps list. A zero width means the
/// column is hidden (narrow window, or no rate engine).
#[derive(Clone, Copy, Debug)]
pub struct AppsCols {
    pub icon: Rect,
    pub name: Rect,
    pub down: Rect,
    pub up: Rect,
    pub session: Rect,
    pub spark: Rect,
    pub boost: Rect,
    pub limit: Rect,
    pub block: Rect,
    pub more: Rect,
}

/// Columns are placed right to left. When the window is narrow
/// the rate slots narrow first, then the activity graph and the
/// session total give up their slots; the name keeps a minimum
/// and nothing ever overlaps.
pub fn apps_cols(body: Rect, s: f32, rate_controls: bool) -> AppsCols {
    let pad = sc(PAD, s);
    let gap = sc(6, s);
    let bh = sc(28, s);
    let more_w = sc(30, s);
    let block_w = sc(58, s);
    let (limit_w, boost_w) = if rate_controls {
        (sc(54, s), sc(58, s))
    } else {
        (0, 0)
    };
    let actions_w = boost_w + limit_w + block_w + more_w + gap * if rate_controls { 3 } else { 1 };
    let icon_w = sc(20, s);
    let name_min = sc(130, s);
    let col_gap = sc(14, s);

    let need = |slot: i32, session: i32, spark: i32| {
        let opt = |w: i32| if w > 0 { w + col_gap } else { 0 };
        pad * 2
            + icon_w
            + sc(12, s)
            + name_min
            + col_gap
            + slot * 2
            + col_gap
            + opt(session)
            + opt(spark)
            + sc(10, s)
            + actions_w
    };
    let candidates = [
        (sc(96, s), sc(84, s), sc(72, s)),
        (sc(80, s), sc(76, s), sc(64, s)),
        (sc(80, s), sc(76, s), 0),
        (sc(80, s), 0, 0),
        (sc(70, s), 0, 0),
    ];
    let fitted = candidates
        .iter()
        .copied()
        .find(|&(a, b, c)| need(a, b, c) <= body.w);
    let (slot, session_w, spark_w) = fitted.unwrap_or(candidates[candidates.len() - 1]);
    // Clamped window (200% on a 1024px work area): even the
    // narrowest candidate cannot fit, and the old fallback
    // left the name 40 logical px wide. The compact fallback
    // takes the room from the pad, the column gaps and the
    // action buttons instead — the rate slots keep their
    // width, so numbers never ellipsize to save the name.
    let compact = fitted.is_none();
    // The compact pad is sc(14), not sc(12): the scrollbar
    // grab strip starts sc(14) from the right edge, and a
    // narrower pad let it overlap the more button.
    let (pad, col_gap, more_w, block_w, limit_w, boost_w, icon_gap, act_gap) = if compact {
        (
            sc(14, s),
            sc(8, s),
            sc(26, s),
            sc(46, s),
            if rate_controls { sc(46, s) } else { 0 },
            if rate_controls { sc(46, s) } else { 0 },
            sc(8, s),
            sc(6, s),
        )
    } else {
        (
            pad,
            col_gap,
            more_w,
            block_w,
            limit_w,
            boost_w,
            sc(12, s),
            sc(10, s),
        )
    };

    let mut x = body.right() - pad;
    let more = Rect::new(x - more_w, 0, more_w, bh);
    x = more.x - gap;
    let block = Rect::new(x - block_w, 0, block_w, bh);
    x = block.x;
    let limit = if rate_controls {
        Rect::new(x - gap - limit_w, 0, limit_w, bh)
    } else {
        Rect::new(x, 0, 0, bh)
    };
    x = limit.x;
    let boost = if rate_controls {
        Rect::new(x - gap - boost_w, 0, boost_w, bh)
    } else {
        Rect::new(x, 0, 0, bh)
    };
    x = boost.x - act_gap;
    let spark = if spark_w > 0 {
        Rect::new(x - col_gap - spark_w, 0, spark_w, bh)
    } else {
        Rect::new(x, 0, 0, bh)
    };
    x = if spark_w > 0 { spark.x } else { x };
    let session = if session_w > 0 {
        Rect::new(x - col_gap - session_w, 0, session_w, bh)
    } else {
        Rect::new(x, 0, 0, bh)
    };
    x = if session_w > 0 { session.x } else { x };
    let up = Rect::new(x - col_gap - slot, 0, slot, bh);
    let down = Rect::new(up.x - sc(4, s) - slot, 0, slot, bh);
    let icon = Rect::new(body.x + pad, 0, icon_w, icon_w);
    let name_x = icon.right() + icon_gap;
    let name = Rect::new(name_x, 0, (down.x - col_gap - name_x).max(0), bh);
    AppsCols {
        icon,
        name,
        down,
        up,
        session,
        spark,
        boost,
        limit,
        block,
        more,
    }
}

/// Column slots for the Connections list.
#[derive(Clone, Copy, Debug)]
pub struct ConnCols {
    pub app: Rect,
    pub remote: Rect,
    pub proto: Rect,
    pub age: Rect,
}

pub fn conn_cols(body: Rect, s: f32) -> ConnCols {
    let pad = sc(PAD, s);
    let gap = sc(14, s);
    let age_w = sc(52, s);
    let proto_w = sc(110, s);
    let app_w = sc(200, s).min(((body.w - pad * 2) / 3).max(sc(100, s)));
    let age = Rect::new(body.right() - pad - age_w, 0, age_w, 0);
    let proto = Rect::new(age.x - gap - proto_w, 0, proto_w, 0);
    let app = Rect::new(body.x + pad, 0, app_w, 0);
    let remote = Rect::new(
        app.right() + gap,
        0,
        (proto.x - gap - app.right() - gap).max(0),
        0,
    );
    ConnCols {
        app,
        remote,
        proto,
        age,
    }
}

/// One bar of an `n`-bar chart inside `plot`: `(x, width)`.
/// Gaps exist only between bars (`n - 1` of them), so the
/// first bar starts at the plot's left edge and the last
/// ends exactly at its right edge, aligned with the labels
/// above the plot. Charging a gap after every bar instead
/// left the last bar one gap short of that edge. Widths
/// differ by at most one pixel (integer slots); `min_w`
/// keeps a bar visible in a narrow plot but never lets it
/// cross the plot's right edge.
pub fn bar_slot(plot: Rect, n: i32, i: i32, gap: i32, min_w: i32) -> (i32, i32) {
    if n <= 0 || plot.w <= 0 || i < 0 || i >= n {
        return (plot.x, 0);
    }
    let step = |k: i32| plot.x + k * (plot.w + gap) / n;
    let x = step(i);
    let w = (step(i + 1) - x - gap).max(min_w).min(plot.right() - x);
    (x, w.max(0))
}

/// Height of the Diagnostics drift card: title, subtitle,
/// then `rows` drift lines (the "and N more" line counts).
/// Built from the same scaled pieces the card paints —
/// lines start at sc(52), each sc(18) tall — because
/// scaling the unscaled total once disagrees with them:
/// at 125% the old sc(54 + rows*18) left the sixth line
/// flush with the card's bottom border and pushed a
/// seventh line a pixel past it. At 100% this is exactly
/// the old height.
pub fn drift_card_h(s: f32, rows: i32) -> i32 {
    if rows <= 0 {
        sc(54, s)
    } else {
        sc(52, s) + rows * sc(18, s) + sc(2, s)
    }
}

/// The switch knob: a square inset equally on every side
/// it touches. Deriving a radius by halving instead
/// (`(h - 2*inset) / 2`, center `h / 2`) dropped the odd
/// pixel at 125%/175% scaling, where the track is 25/35px
/// tall: the knob sat a pixel high, with a wider margin
/// below than above or beside it. The bounding rect keeps
/// the odd diameter, so every margin is the inset exactly.
pub fn switch_knob(track: Rect, inset: i32, on: bool) -> Rect {
    let d = (track.h - inset * 2).max(0);
    let x = if on {
        track.right() - inset - d
    } else {
        track.x + inset
    };
    Rect::new(x, track.y + inset, d, d)
}

/// Tops of a Game Boost card's title and hint, measured
/// from the card's top. The two lines are one block (20 +
/// 2 gap + 18) centered in the 64px card, the same rule
/// the switch beside them uses. Placing each line at its
/// own scaled offset instead (12 and 34) let the pieces
/// round apart at 125%/175%: the block sat a pixel low
/// while the switch sat a pixel high, so text and switch
/// disagreed about the card's center by a full pixel.
pub fn boost_text_tops(card_h: i32, s: f32) -> (i32, i32) {
    let block = sc(20, s) + sc(2, s) + sc(18, s);
    let top = (card_h - block) / 2;
    (top, top + sc(20, s) + sc(2, s))
}

/// Tops of a detail tile's label and value, measured from
/// the tile's top. The two lines are one block (16, a 2 gap,
/// then 20) centered in the 52px tile. Placing each line at
/// its own fixed offset instead (8 and 26) left the block
/// low at every scale: its center sat 1px below the tile's
/// at 100%/125% and 2px below at 175%/200%.
pub fn tile_text_tops(tile_h: i32, s: f32) -> (i32, i32) {
    let block = sc(16, s) + sc(2, s) + sc(20, s);
    let top = (tile_h - block) / 2;
    (top, top + sc(16, s) + sc(2, s))
}

/// Tops of the Latency hero card's label, number, grade
/// badge and unit, measured from the card's top. Label and
/// number are one block (18 + 2 gap + 56) centered in the
/// 112px card; the badge centers on the number and the
/// unit keeps its old offset from the number's top, so all
/// four share the card's center. Fixed offsets instead
/// (14/30/44/52) left the block 6px high at 100% — 14px
/// above it, 26px below — with the badge and unit centered
/// on two different lines again.
pub fn hero_tops(hero_h: i32, s: f32) -> (i32, i32, i32, i32) {
    let block = sc(18, s) + sc(2, s) + sc(56, s);
    let label = (hero_h - block) / 2;
    let num = label + sc(18, s) + sc(2, s);
    let badge = num + (sc(56, s) - sc(28, s)) / 2;
    (label, num, badge, num + sc(22, s))
}

/// Latency flow heights: hero, tiles, graph, Guard row and
/// the gap between them, plus the whole content height.
/// The graph fills a tall window exactly (no scroll); in a
/// clamped window it keeps a readable minimum and the view
/// scrolls instead of the tiles painting over the Guard
/// row, which the old bottom-anchored Guard allowed at
/// 200% on a 1024x600 work area.
pub fn latency_flow(inner_h: i32, s: f32) -> (i32, i32, i32, i32, i32, i32) {
    let (hero, tile, guard, gap) = (sc(112, s), sc(64, s), sc(32, s), sc(12, s));
    let fixed = hero + tile + guard + gap * 3;
    let graph = (inner_h - fixed).max(sc(96, s));
    (hero, tile, graph, guard, gap, fixed + graph)
}

/// Usage flow heights: budget card, per-day chart, header
/// row, the gap after each card, and what is left for the
/// list. In a clamped window the gaps and cards compress,
/// then the chart yields entirely, so the fixed cards
/// never paint under the status bar and the list keeps a
/// heading and a row where the window allows it at all.
pub fn usage_flow(
    inner_h: i32,
    s: f32,
    has_budget: bool,
    has_chart: bool,
) -> (i32, i32, i32, i32, i32) {
    let mut budget = if has_budget { sc(58, s) } else { 0 };
    let mut chart = if has_chart { sc(86, s) } else { 0 };
    let mut header = sc(30, s);
    let mut gap = sc(10, s);
    let cards = i32::from(has_budget) + i32::from(has_chart);
    let fixed =
        |b: i32, c: i32, h: i32, g: i32| b + c + h + g * (i32::from(b > 0) + i32::from(c > 0));
    // A heading (24) and one row (40) is the list worth
    // keeping; below that the cards give up more.
    let list_min = sc(64, s);
    let mut excess = fixed(budget, chart, header, gap) + list_min - inner_h;
    if excess > 0 && cards > 0 {
        let cut = (gap - sc(6, s)).min(excess / cards.max(1) + 1);
        gap -= cut.max(0);
        excess = fixed(budget, chart, header, gap) + list_min - inner_h;
    }
    if excess > 0 && chart > 0 {
        chart = (chart - excess).max(sc(56, s));
        excess = fixed(budget, chart, header, gap) + list_min - inner_h;
    }
    if excess > 0 && chart > 0 {
        chart = 0;
        excess = fixed(budget, chart, header, gap) + list_min - inner_h;
    }
    if excess > 0 && budget > 0 {
        budget = (budget - excess).max(sc(46, s));
        excess = fixed(budget, chart, header, gap) + list_min - inner_h;
    }
    if excess > 0 {
        header = (header - excess).max(sc(26, s));
    }
    // A window too short for even the minimums: the header
    // takes what there is and the list is empty, never a
    // negative height painting past the body.
    if fixed(budget, chart, header, gap) > inner_h {
        budget = 0;
        chart = 0;
        header = header.min(inner_h.max(0));
    }
    let list = (inner_h - fixed(budget, chart, header, gap)).max(0);
    (budget, chart, header, gap, list)
}

/// How many Diagnostics drift lines fit: the header, the
/// drift card and a usable slice of the report must all
/// stay inside the body. Lines past the fit fold into the
/// "and N more" line (which itself takes a row), so a long
/// drift list in a clamped window compresses the card
/// instead of painting it under the status bar.
pub fn diag_drift_shown(inner_h: i32, s: f32, drift_len: usize) -> usize {
    // Header (30) + its gap (4), the gap under the card
    // (10), and at least a few report lines (48).
    let avail = inner_h - sc(30, s) - sc(4, s) - sc(10, s) - sc(48, s);
    let mut shown = drift_len.min(6);
    loop {
        let rows = shown as i32 + i32::from(drift_len > shown);
        if shown == 0 || drift_card_h(s, rows) <= avail {
            return shown;
        }
        shown -= 1;
    }
}

/// Header tab widths for measured label widths inside
/// `avail`: each tab is its label plus a shared pad (at
/// most `max_pad`). When the labels alone are wider than
/// the room — 200% on a 1024px work area — the tabs shrink
/// in proportion and the labels ellipsize, instead of the
/// old minimum pad pushing the last tab into the menu
/// button. The widths never sum past `avail`.
pub fn tab_widths(label_ws: &[i32], avail: i32, max_pad: i32) -> Vec<i32> {
    let n = label_ws.len() as i32;
    if n == 0 || avail <= 0 {
        return vec![0; label_ws.len()];
    }
    let labels: i32 = label_ws.iter().sum();
    if labels <= 0 {
        return vec![avail / n; label_ws.len()];
    }
    if labels + n * max_pad <= avail {
        return label_ws.iter().map(|w| w + max_pad).collect();
    }
    let pad = ((avail - labels) / n).clamp(0, max_pad);
    if labels + pad * n <= avail && pad > 0 {
        return label_ws.iter().map(|w| w + pad).collect();
    }
    if labels <= avail {
        // Labels fit with no pad to spare: exact widths,
        // the odd pixels stay as a gap before the menu.
        return label_ws.to_vec();
    }
    let mut widths: Vec<i32> = label_ws
        .iter()
        .map(|w| (w * avail / labels).max(0))
        .collect();
    let mut left = avail - widths.iter().sum::<i32>();
    let mut i = 0;
    while left > 0 && !widths.is_empty() {
        let idx = i % widths.len();
        widths[idx] += 1;
        left -= 1;
        i += 1;
    }
    widths
}

/// Toolbar search width for the room actually left: the
/// preferred 160..300, but never wider than `avail` — the
/// old minimum clamp painted the box over the Focus switch
/// when a long profile chip took the left side.
pub fn search_width(avail: i32, s: f32) -> i32 {
    avail.clamp(0, sc(300, s))
}

/// Widest a profile chip may be while still leaving the
/// search its minimum and both gaps, capped at the usual
/// 180. A long profile name ellipsizes in the chip instead
/// of starving the search box beside it.
pub fn profile_chip_cap(right: i32, left: i32, s: f32) -> i32 {
    (right - sc(24, s) - sc(160, s) - sc(10, s) - left).clamp(0, sc(180, s))
}

/// One Page Up / Page Down step in a scrolling text box:
/// the notes viewport, less one line of overlap so the
/// reader keeps their place — not half the window height,
/// which overshot the dialog's notes box.
pub fn page_step(view_h: i32, line_h: i32) -> i32 {
    if view_h <= 0 || line_h <= 0 {
        return line_h.max(0);
    }
    (view_h - line_h).max(line_h)
}

pub fn row_height(s: f32) -> i32 {
    sc(ROW_H, s)
}

pub fn conn_row_height(s: f32) -> i32 {
    sc(CONN_ROW_H, s)
}

/// First visible row and how many fit, for virtual drawing.
pub fn visible_range(body_h: i32, rh: i32, scroll: i32, count: usize) -> (usize, usize) {
    if rh <= 0 || count == 0 {
        return (0, 0);
    }
    let first = (scroll / rh).max(0) as usize;
    let n = ((body_h + rh - 1) / rh + 1) as usize;
    (first.min(count), n.min(count.saturating_sub(first)))
}

/// Max scroll offset in pixels.
pub fn max_scroll(body_h: i32, rh: i32, count: usize) -> i32 {
    ((count as i32).saturating_mul(rh) - body_h).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcentered_centers_measured_content_exactly() {
        let r = Rect::new(10, 100, 300, 64);
        // Two 17px lines in a 64px banner: 15px above and below.
        assert_eq!(r.vcentered(34), Rect::new(10, 115, 300, 34));
        // Odd slack puts the extra pixel below, never above.
        assert_eq!(Rect::new(0, 0, 10, 63).vcentered(34).y, 14);
        // Full, taller, or unmeasured content keeps the box.
        assert_eq!(r.vcentered(64), r);
        assert_eq!(r.vcentered(90), r);
        assert_eq!(r.vcentered(0), r);
    }

    #[test]
    fn row_elements_share_one_center_at_every_scale() {
        // Row 48, icon 20, spark 22, button 28, all scaled.
        // Centers doubled (2*y + h) so halves stay exact: at
        // 125%/175% the icon and spark are odd-height, and
        // centering them by halving mid and height separately
        // put them a full pixel below the buttons.
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let row = Rect::new(0, 0, 900, sc(ROW_H, s));
            let centers: Vec<i32> = [sc(20, s), sc(22, s), sc(28, s)]
                .iter()
                .map(|&h| {
                    let r = Rect::new(0, 0, 10, h).center_in(row, h);
                    2 * r.y + r.h
                })
                .collect();
            assert!(
                centers.iter().max().unwrap() - centers.iter().min().unwrap() <= 1,
                "centers drift at {s}: {centers:?}"
            );
            // The odd pixel always lands below, never above.
            for &h in &[sc(20, s), sc(22, s), sc(28, s)] {
                let r = Rect::new(0, 0, 10, h).center_in(row, h);
                assert!(row.bottom() - r.bottom() >= r.y - row.y);
                assert!(row.bottom() - r.bottom() - (r.y - row.y) <= 1);
            }
        }
        // Exact 125% case: row 60, icon 25 at y=17 (was 18),
        // button 35 at y=12; doubled centers 59 and 59.
        let row = Rect::new(0, 0, 900, 60);
        assert_eq!(Rect::new(0, 0, 25, 25).center_in(row, 25).y, 17);
        assert_eq!(Rect::new(0, 0, 10, 35).center_in(row, 35).y, 12);
    }

    #[test]
    fn boost_card_text_and_switch_share_one_center() {
        // Card 64, switch 20 tall, title 20 + gap 2 + hint 18,
        // all scaled. Doubled centers so halves stay exact:
        // the text block and the switch must agree exactly at
        // every scale, not sit a pixel apart at 125%/175%.
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let card_h = sc(64, s);
            let (title_y, hint_y) = boost_text_tops(card_h, s);
            let block_center2 = title_y + hint_y + sc(18, s);
            let switch_y = (card_h - sc(20, s)) / 2;
            assert_eq!(block_center2, 2 * switch_y + sc(20, s), "scale {s}");
            assert_eq!(hint_y - title_y, sc(20, s) + sc(2, s), "scale {s}");
        }
        // Exact tops: unchanged at 100%, a pixel up at 125%
        // (was 15/43) and 175% (was 21/60).
        assert_eq!(boost_text_tops(sc(64, 1.0), 1.0), (12, 34));
        assert_eq!(boost_text_tops(sc(64, 1.25), 1.25), (14, 42));
        assert_eq!(boost_text_tops(sc(64, 1.75), 1.75), (20, 59));
    }

    #[test]
    fn detail_tile_text_is_centered_in_its_tile() {
        // Tile 52, label 16 + gap 2 + value 20, all scaled.
        // Doubled centers so halves stay exact: the block
        // must sit on the tile's center (within the odd
        // pixel at 125%/150%), not 1-2px low as the fixed
        // 8/26 offsets left it.
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let tile_h = sc(52, s);
            let (label_y, value_y) = tile_text_tops(tile_h, s);
            let block_center2 = label_y + value_y + sc(20, s);
            assert!((block_center2 - tile_h).abs() <= 1, "scale {s}");
            assert_eq!(value_y - label_y, sc(16, s) + sc(2, s), "scale {s}");
        }
        assert_eq!(tile_text_tops(sc(52, 1.0), 1.0), (7, 25));
        assert_eq!(tile_text_tops(sc(52, 1.25), 1.25), (8, 31));
        assert_eq!(tile_text_tops(sc(52, 1.75), 1.75), (12, 44));
        assert_eq!(tile_text_tops(sc(52, 2.0), 2.0), (14, 50));
    }

    #[test]
    fn the_latency_hero_block_is_centered_in_its_card() {
        // Card 112, label 18 + gap 2 + number 56, all scaled.
        // Doubled centers so halves stay exact: the block sits
        // on the card's center and the badge on the number's,
        // not 6px high with each piece on its own line as the
        // fixed 14/30/44/52 offsets left them.
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let hero_h = sc(112, s);
            let (label_y, num_y, badge_y, unit_y) = hero_tops(hero_h, s);
            let block_center2 = label_y + num_y + sc(56, s);
            assert!((block_center2 - hero_h).abs() <= 1, "scale {s}");
            let badge_center2 = 2 * badge_y + sc(28, s);
            let num_center2 = 2 * num_y + sc(56, s);
            assert!((badge_center2 - num_center2).abs() <= 1, "scale {s}");
            assert_eq!(unit_y - num_y, sc(22, s), "scale {s}");
        }
        assert_eq!(hero_tops(sc(112, 1.0), 1.0), (18, 38, 52, 60));
        assert_eq!(hero_tops(sc(112, 1.25), 1.25), (22, 48, 65, 76));
        assert_eq!(hero_tops(sc(112, 1.75), 1.75), (31, 67, 91, 106));
        assert_eq!(hero_tops(sc(112, 2.0), 2.0), (36, 76, 104, 120));
    }

    #[test]
    fn frame_fits_and_orders() {
        let f = frame(1000, 640, 1.0, true);
        assert_eq!(f.header.bottom(), f.toolbar.y);
        assert_eq!(f.toolbar.bottom(), f.body.y);
        assert_eq!(f.body.bottom(), f.status.y);
        assert_eq!(f.status.bottom(), 640);
        let g = frame(1000, 640, 1.0, false);
        assert_eq!(g.toolbar.h, 0);
        assert_eq!(g.header.bottom(), g.body.y);
    }

    #[test]
    fn frame_never_inverts_when_tiny() {
        let f = frame(200, 40, 2.0, true);
        assert!(f.body.h >= 0);
        assert!(f.status.y >= f.toolbar.bottom());
    }

    fn assert_ordered(c: &AppsCols, body: Rect) {
        assert!(c.icon.right() <= c.name.x);
        assert!(c.name.right() <= c.down.x);
        assert!(c.down.right() <= c.up.x);
        let mut x = c.up.right();
        for r in [c.session, c.spark, c.boost, c.limit, c.block, c.more] {
            if r.w > 0 {
                assert!(x <= r.x, "overlap at {r:?}");
                x = r.right();
            }
        }
        assert!(c.more.right() <= body.right());
    }

    #[test]
    fn cols_never_overlap() {
        for w in [760, 900, 1000, 1400] {
            for rc in [true, false] {
                let f = frame(w, 600, 1.0, true);
                let c = apps_cols(f.body, 1.0, rc);
                assert_ordered(&c, f.body);
                assert!(c.name.w >= 100, "name too narrow at {w}");
            }
        }
    }

    #[test]
    fn cols_drop_extras_when_narrow() {
        let wide = apps_cols(frame(1400, 600, 1.0, true).body, 1.0, true);
        assert!(wide.spark.w > 0 && wide.session.w > 0);
        let narrow = apps_cols(frame(760, 600, 1.0, true).body, 1.0, true);
        assert_eq!(narrow.spark.w, 0);
    }

    #[test]
    fn cols_without_engine_hide_rate_buttons() {
        let c = apps_cols(frame(1000, 600, 1.0, true).body, 1.0, false);
        assert_eq!(c.boost.w, 0);
        assert_eq!(c.limit.w, 0);
        assert!(c.block.w > 0);
    }

    #[test]
    fn cols_scale_stable() {
        for s in [1.0, 1.25, 1.5, 2.0] {
            let f = frame(
                (MIN_W as f32 * s) as i32,
                (MIN_H as f32 * s) as i32,
                s,
                true,
            );
            let c = apps_cols(f.body, s, true);
            assert_ordered(&c, f.body);
            assert!(c.name.w > 0);
        }
    }

    #[test]
    fn conn_cols_fit() {
        for w in [760, 1200] {
            let c = conn_cols(Rect::new(0, 0, w, 400), 1.0);
            assert!(c.app.right() < c.remote.x);
            assert!(c.remote.right() < c.proto.x);
            assert!(c.proto.right() < c.age.x);
            assert!(c.remote.w > 100);
        }
    }

    #[test]
    fn day_bars_span_the_plot_edge_to_edge() {
        // 30 days, 3px gaps: only 29 gaps exist, so the bars
        // fill the plot exactly and the last one ends flush
        // with the right edge the labels align to.
        let plot = Rect::new(36, 0, 668, 44);
        let slots: Vec<(i32, i32)> = (0..30).map(|i| bar_slot(plot, 30, i, 3, 2)).collect();
        assert_eq!(slots[0].0, plot.x);
        assert_eq!(slots[29].0 + slots[29].1, plot.right());
        for pair in slots.windows(2) {
            assert_eq!(pair[1].0 - (pair[0].0 + pair[0].1), 3, "gap drifted");
        }
        let widths: Vec<i32> = slots.iter().map(|s| s.1).collect();
        assert!(widths.iter().max().unwrap() - widths.iter().min().unwrap() <= 1);
        // Exact small case: 3 bars in 32px with 4px gaps are
        // 8px each at 0, 12, 24 — no trailing gap charged.
        let small = Rect::new(0, 0, 32, 10);
        assert_eq!(bar_slot(small, 3, 0, 4, 2), (0, 8));
        assert_eq!(bar_slot(small, 3, 1, 4, 2), (12, 8));
        assert_eq!(bar_slot(small, 3, 2, 4, 2), (24, 8));
        // A single bar is the whole plot; nonsense stays empty.
        assert_eq!(bar_slot(plot, 1, 0, 3, 2), (plot.x, plot.w));
        assert_eq!(bar_slot(plot, 0, 0, 3, 2), (plot.x, 0));
        assert_eq!(bar_slot(plot, 30, 30, 3, 2), (plot.x, 0));
    }

    #[test]
    fn equal_tiles_differ_by_at_most_one_pixel() {
        // Five Latency tiles in 722px with 12px gaps: the old
        // floor-divide gave four 134px tiles and dumped the
        // 4px remainder on the last (138px). Equal slots
        // spread it one pixel per tile instead.
        let row = Rect::new(20, 0, 722, 64);
        let slots: Vec<(i32, i32)> = (0..5).map(|i| bar_slot(row, 5, i, 12, 0)).collect();
        assert_eq!(
            slots,
            vec![(20, 134), (166, 135), (313, 135), (460, 135), (607, 135)]
        );
        assert_eq!(slots[4].0 + slots[4].1, row.right());
        // Four detail tiles, 723px, 10px gaps: widths 174/175,
        // never a 177px last tile, gaps exact throughout.
        let row = Rect::new(0, 0, 723, 52);
        let slots: Vec<(i32, i32)> = (0..4).map(|i| bar_slot(row, 4, i, 10, 0)).collect();
        for pair in slots.windows(2) {
            assert_eq!(pair[1].0 - (pair[0].0 + pair[0].1), 10);
        }
        let widths: Vec<i32> = slots.iter().map(|s| s.1).collect();
        assert!(widths.iter().max().unwrap() - widths.iter().min().unwrap() <= 1);
        assert_eq!(slots[3].0 + slots[3].1, row.right());
    }

    #[test]
    fn the_drift_card_always_contains_its_lines() {
        // 100% is unchanged from the old sc(54 + rows*18).
        assert_eq!(drift_card_h(1.0, 0), 54);
        assert_eq!(drift_card_h(1.0, 6), 162);
        assert_eq!(drift_card_h(1.0, 7), 180);
        // 125%: lines are 23px from y=65, so six end at 203
        // and seven at 226 — the old card was 203/225, flush
        // with the border, then a pixel past it.
        assert_eq!(drift_card_h(1.25, 6), 206);
        assert_eq!(drift_card_h(1.25, 7), 229);
        // Every scale keeps the last line inside, with the
        // same bottom padding the 100% card always had.
        for s in [1.0, 1.25, 1.5, 2.0] {
            for rows in 1..=7 {
                let last_bottom = sc(52, s) + rows * sc(18, s);
                assert_eq!(drift_card_h(s, rows) - last_bottom, sc(2, s));
            }
            // No drift: subtitle ends at sc(48), card sc(54).
            assert_eq!(drift_card_h(s, 0) - sc(48, s), sc(6, s));
        }
    }

    #[test]
    fn the_switch_knob_is_inset_equally_at_every_scale() {
        // Track 36x20 scaled, inset 3 scaled: 100% and 150%
        // are unchanged from the old radius math; 125%
        // (45x25, inset 4) and 175% (63x35, inset 5) keep
        // the odd diameter instead of sitting a pixel high.
        for (track, inset, d) in [
            (Rect::new(10, 20, 36, 20), 3, 14),
            (Rect::new(10, 20, 45, 25), 4, 17),
            (Rect::new(10, 20, 54, 30), 5, 20),
            (Rect::new(10, 20, 63, 35), 5, 25),
            (Rect::new(10, 20, 72, 40), 6, 28),
        ] {
            for on in [false, true] {
                let k = switch_knob(track, inset, on);
                assert_eq!((k.w, k.h), (d, d));
                assert_eq!(k.y - track.y, inset);
                assert_eq!(track.bottom() - k.bottom(), inset);
                let side = if on {
                    track.right() - k.right()
                } else {
                    k.x - track.x
                };
                assert_eq!(side, inset);
            }
        }
    }

    #[test]
    fn keyboard_menus_open_at_the_focused_control() {
        // Bottom-left of the focused control, exactly.
        assert_eq!(menu_anchor(Rect::new(20, 100, 300, 48)), (20, 148));
        assert_eq!(menu_anchor(Rect::new(0, 0, 40, 28)), (0, 28));
        // Menu key always; F10 only with Shift.
        assert!(is_context_menu_key(0x5D, false));
        assert!(is_context_menu_key(0x5D, true));
        assert!(is_context_menu_key(0x79, true));
        assert!(!is_context_menu_key(0x79, false));
        assert!(!is_context_menu_key(0x0D, true));
    }

    #[test]
    fn a_dialog_answers_tab_enter_and_space_only() {
        // The standard dialog keys, plain.
        for vk in [0x09, 0x0D, 0x20] {
            assert!(is_dialog_key(vk, false), "{vk:#x}");
            // With Ctrl they are app chords (Ctrl+Tab cycles
            // views), never dialog keys.
            assert!(!is_dialog_key(vk, true), "ctrl {vk:#x}");
        }
        // Esc closes (the caller), arrows scroll the list
        // behind, letters search, F10 opens menus: none of
        // them reach into a dialog.
        for vk in [0x1B, 0x26, 0x28, 0x21, 0x22, 0x24, 0x23, 0x46, 0x79, 0x5D] {
            assert!(!is_dialog_key(vk, false), "{vk:#x}");
        }
    }

    #[test]
    fn holding_enter_or_space_presses_once_not_on_every_repeat() {
        // First down transition presses; autorepeats do not.
        for vk in [0x0D, 0x20] {
            assert!(may_press(vk, false), "{vk:#x}");
            assert!(!may_press(vk, true), "held {vk:#x}");
        }
        // Movement keys are not presses and keep repeating.
        for vk in [0x09, 0x26, 0x28, 0x21, 0x22] {
            assert!(may_press(vk, true), "held {vk:#x}");
        }
    }

    #[test]
    fn tab_steps_wrap_and_resume_from_identity() {
        // Plain stepping and both wraps.
        assert_eq!(tab_step(4, Some(0), false), Some(1));
        assert_eq!(tab_step(4, Some(3), false), Some(0));
        assert_eq!(tab_step(4, Some(2), true), Some(1));
        assert_eq!(tab_step(4, Some(0), true), Some(3));
        // Nothing focused (or the focused control scrolled
        // off / was filtered out): start at an end, never at
        // a stale index.
        assert_eq!(tab_step(4, None, false), Some(0));
        assert_eq!(tab_step(4, None, true), Some(3));
        // A position past the end (the list shrank under it)
        // is treated the same way, not stepped from.
        assert_eq!(tab_step(4, Some(9), false), Some(0));
        assert_eq!(tab_step(4, Some(9), true), Some(3));
        // One control steps onto itself; none stays none.
        assert_eq!(tab_step(1, Some(0), false), Some(0));
        assert_eq!(tab_step(1, None, true), Some(0));
        assert_eq!(tab_step(0, None, false), None);
        assert_eq!(tab_step(0, Some(0), true), None);
    }

    #[test]
    fn a_tooltip_answers_to_focus_as_well_as_hover() {
        // Keyboard alone: nothing before the delay, the tip
        // at exactly the delay, like hover.
        assert_eq!(tip_source(None, Some(599), 600), None);
        assert_eq!(tip_source(None, Some(600), 600), Some(TipSource::Keyboard));
        // Pointer alone, same boundary.
        assert_eq!(tip_source(Some(599), None, 600), None);
        assert_eq!(tip_source(Some(600), None, 600), Some(TipSource::Pointer));
        // Neither side on a tipped control: no tip.
        assert_eq!(tip_source(None, None, 600), None);
        // Pointer parked for a minute, then a Tab 700 ms ago:
        // the keyboard is the input in use, its tip shows.
        assert_eq!(
            tip_source(Some(60_000), Some(700), 600),
            Some(TipSource::Keyboard)
        );
        // The Tab just landed: the parked pointer's tip hides
        // instead of lingering over the wrong control.
        assert_eq!(tip_source(Some(60_000), Some(0), 600), None);
        // Mouse moved onto a control after the Tab rested:
        // pointer wins once it has rested, hides before.
        assert_eq!(
            tip_source(Some(700), Some(60_000), 600),
            Some(TipSource::Pointer)
        );
        assert_eq!(tip_source(Some(100), Some(60_000), 600), None);
    }

    #[test]
    fn a_paste_lands_as_one_clean_line() {
        // First line only; the rest of the clipboard stays out.
        assert_eq!(pasted_text("chrome\r\nsecond", 64, false), "chrome");
        assert_eq!(pasted_text("\nchrome", 64, false), "");
        // Control characters never reach the editor.
        assert_eq!(pasted_text("a\tb\u{7}c", 64, false), "abc");
        // Room is a hard cap, counted in characters.
        assert_eq!(pasted_text("abcdef", 3, false), "abc");
        assert_eq!(pasted_text("abcdef", 0, false), "");
        // The rate box keeps the digits of what was copied.
        assert_eq!(pasted_text("1,000 KB/s", 6, true), "1000");
        assert_eq!(pasted_text("12345678", 6, true), "123456");
    }

    #[test]
    fn ctrl_backspace_deletes_the_previous_word() {
        let mut t = String::from("google chrome");
        delete_previous_word(&mut t);
        assert_eq!(t, "google ");
        // Trailing spaces go with the word they follow.
        let mut t = String::from("google chrome  ");
        delete_previous_word(&mut t);
        assert_eq!(t, "google ");
        // Punctuation is its own word, one step at a time.
        let mut t = String::from("foo.bar");
        delete_previous_word(&mut t);
        assert_eq!(t, "foo.");
        delete_previous_word(&mut t);
        assert_eq!(t, "foo");
        // A rate is one word; underscores join, accents count.
        let mut t = String::from("1000");
        delete_previous_word(&mut t);
        assert_eq!(t, "");
        let mut t = String::from("my_app café");
        delete_previous_word(&mut t);
        assert_eq!(t, "my_app ");
        delete_previous_word(&mut t);
        assert_eq!(t, "");
        // Nothing but spaces, and nothing at all.
        let mut t = String::from("   ");
        delete_previous_word(&mut t);
        assert_eq!(t, "");
        let mut t = String::new();
        delete_previous_word(&mut t);
        assert_eq!(t, "");
    }

    #[test]
    fn clamped_views_never_overlap_or_paint_under_the_status_bar() {
        // The clamped window: the work area caps the scaled
        // minimum, so at 200% the window is 1024x600 physical
        // and every fixed height doubles into half the room.
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let (w, h) = if s == 2.0 {
                (1024, 600)
            } else {
                ((MIN_W as f32 * s) as i32, (MIN_H as f32 * s) as i32)
            };
            // Latency (no toolbar): sequential flow, the
            // Guard row starts after the tiles end, and the
            // scroll range covers exactly the overflow.
            let f = frame(w, h, s, false);
            let inner_h = f.body.h - sc(PAD, s) * 2;
            let (hero, tile, graph, guard, gap, total) = latency_flow(inner_h, s);
            assert_eq!(total, hero + tile + graph + guard + gap * 3, "scale {s}");
            assert!(graph >= sc(96, s), "scale {s}");
            if total <= inner_h {
                assert_eq!(total, inner_h, "graph fills a tall window, scale {s}");
            }
            // Usage (toolbar): fixed cards plus the list fit
            // the inner height exactly, in every combination.
            let f = frame(w, h, s, true);
            let inner_h = f.body.h - sc(14, s);
            for (budget, chart) in [(true, true), (true, false), (false, true), (false, false)] {
                let (b, c, head, gap, list) = usage_flow(inner_h, s, budget, chart);
                let gaps = gap * (i32::from(b > 0) + i32::from(c > 0));
                assert_eq!(
                    b + c + head + gaps + list,
                    inner_h,
                    "scale {s} {budget} {chart}"
                );
                assert!(list >= 0 && head > 0, "scale {s}");
                if b > 0 {
                    assert!(b >= sc(46, s), "scale {s}");
                }
                if c > 0 {
                    assert!(c >= sc(56, s), "scale {s}");
                }
            }
            // Diagnostics: header, drift card, gap and a
            // report slice fit the inner height.
            let f = frame(w, h, s, false);
            let inner_h = f.body.h - sc(14, s);
            for len in [0usize, 1, 6, 20] {
                let shown = diag_drift_shown(inner_h, s, len);
                let rows = shown as i32 + i32::from(len > shown);
                let used = sc(30, s) + sc(4, s) + drift_card_h(s, rows) + sc(10, s);
                assert!(used <= inner_h, "scale {s} len {len}: {used} > {inner_h}");
                assert!(shown <= len.min(6), "scale {s}");
            }
        }
        // Exact clamped case, 200% in 1024x600: Latency
        // scrolls (content 680 in a 348 inner), Usage hides
        // the chart and compresses the budget to 48 logical,
        // Diagnostics shows 2 drift lines plus "and N more".
        let f = frame(1024, 600, 2.0, false);
        assert_eq!(
            latency_flow(f.body.h - 80, 2.0),
            (224, 128, 192, 64, 24, 680)
        );
        let f = frame(1024, 600, 2.0, true);
        assert_eq!(
            usage_flow(f.body.h - 28, 2.0, true, true),
            (96, 0, 60, 12, 128)
        );
        let f = frame(1024, 600, 2.0, false);
        assert_eq!(diag_drift_shown(f.body.h - 28, 2.0, 20), 2);
        assert_eq!(diag_drift_shown(f.body.h - 28, 2.0, 0), 0);
        // A tall window is unchanged: desired heights, the
        // chart stays, the list takes the rest.
        assert_eq!(usage_flow(800, 1.0, true, true), (58, 86, 30, 10, 606));
        assert_eq!(latency_flow(800, 1.0).5, 800);
    }

    #[test]
    fn tabs_shrink_instead_of_running_into_the_menu() {
        // Room to spare: label plus the full pad.
        assert_eq!(tab_widths(&[40, 90], 300, 18), vec![58, 108]);
        // Tight: the shared pad shrinks, labels intact.
        assert_eq!(tab_widths(&[40, 90], 142, 18), vec![46, 96]);
        // Labels alone too wide (200% on 1024px, measured
        // labels past the room): proportional shrink, the
        // sum is exactly the room, never past it.
        let labels = [62, 172, 112, 158, 82, 176];
        let widths = tab_widths(&labels, 696, 36);
        assert_eq!(widths.iter().sum::<i32>(), 696);
        for (w, l) in widths.iter().zip(labels.iter()) {
            assert!(*w > 0 && *w < *l, "{widths:?}");
        }
        // No room at all stays empty, not negative.
        assert_eq!(tab_widths(&labels, 0, 36), vec![0; 6]);
        assert_eq!(tab_widths(&labels, -10, 36), vec![0; 6]);
    }

    #[test]
    fn search_never_paints_over_the_focus_switch() {
        for s in [1.0, 1.25, 1.5, 1.75, 2.0] {
            // Long profile chip at 200%/1024: the chip cap
            // leaves the search its minimum, and the search
            // width never exceeds the room left for it.
            let right = sc(244, s);
            let left = sc(20, s);
            let cap = profile_chip_cap(right, left, s);
            assert!(cap <= sc(180, s), "scale {s}");
            let after_chip = left + cap + sc(10, s);
            let avail = right - sc(24, s) - after_chip;
            assert!(avail >= sc(160, s) || cap == 0, "scale {s}: avail {avail}");
            assert!(search_width(avail, s) <= avail.max(0), "scale {s}");
            // Starved room: shrink, never the old 160 floor.
            assert_eq!(search_width(sc(40, s), s), sc(40, s));
            assert_eq!(search_width(-5, s), 0);
            assert_eq!(search_width(sc(900, s), s), sc(300, s));
        }
    }

    #[test]
    fn page_step_is_the_notes_viewport_not_the_window() {
        // Viewport 300, line 48: one page keeps a line of
        // overlap; a tiny viewport still steps one line.
        assert_eq!(page_step(300, 48), 252);
        assert_eq!(page_step(60, 48), 48);
        assert_eq!(page_step(0, 48), 48);
    }

    #[test]
    fn apps_name_survives_the_clamped_window() {
        // 200% on 1024px: the compact fallback keeps the
        // name readable (was 80 physical px, 40 logical)
        // and every column ordered, rates unshrunk.
        let body = frame(1024, 600, 2.0, true).body;
        let c = apps_cols(body, 2.0, true);
        assert_ordered(&c, body);
        assert!(c.name.w >= sc(100, 2.0), "name {}px", c.name.w);
        assert_eq!(c.down.w, sc(70, 2.0));
        assert_eq!(c.boost.w, sc(46, 2.0));
        // The more button ends clear of the scrollbar grab
        // strip, which starts sc(14) from the right edge:
        // the compact pad used to be sc(12), so the strip
        // overlapped the button by 3-4px at this size.
        assert!(c.more.right() <= body.right() - sc(14, 2.0));
        let c = apps_cols(body, 2.0, false);
        assert_ordered(&c, body);
        assert!(c.more.right() <= body.right() - sc(14, 2.0));
        // Normal sizes keep the full buttons.
        let c = apps_cols(frame(1400, 600, 1.0, true).body, 1.0, true);
        assert_eq!(c.boost.w, 58);
        assert_eq!(c.more.w, 30);
    }

    #[test]
    fn a_title_strip_needs_160px_and_its_whole_top() {
        let work = Rect::new(0, 0, 1920, 1040);
        // Comfortably on-screen, and exactly 160px showing.
        assert!(title_strip_visible(Rect::new(100, 100, 1040, 680), &[work]));
        assert!(title_strip_visible(
            Rect::new(1920 - 160, 0, 1040, 680),
            &[work]
        ));
        // 159px showing is not a title bar anyone can grab.
        assert!(!title_strip_visible(
            Rect::new(1920 - 159, 0, 1040, 680),
            &[work]
        ));
        assert!(!title_strip_visible(
            Rect::new(-1040 + 159, 0, 1040, 680),
            &[work]
        ));
        // Top sliced by the work area's top edge, however
        // wide the overlap: the strip is not whole.
        assert!(!title_strip_visible(Rect::new(100, -1, 1040, 680), &[work]));
        // Top strip below the work area's bottom edge.
        assert!(!title_strip_visible(
            Rect::new(100, 1040 - 31, 1040, 680),
            &[work]
        ));
        assert!(title_strip_visible(
            Rect::new(100, 1040 - 32, 1040, 680),
            &[work]
        ));
        // No work areas, no window: never on-screen.
        assert!(!title_strip_visible(Rect::new(0, 0, 1040, 680), &[]));
        assert!(!title_strip_visible(Rect::new(0, 0, 0, 680), &[work]));
    }

    #[test]
    fn a_maximized_window_overhanging_by_its_frame_is_home() {
        let work = Rect::new(0, 0, 1920, 1040);
        // The maximized rect Windows reports: frame border
        // past every work-area edge. The normal criterion
        // calls it off-screen; the maximized one must not,
        // at any DPI's border thickness.
        for border in [4, 8, 16, 24] {
            let win = Rect::new(-border, -border, 1920 + 2 * border, 1040 + 2 * border);
            assert!(!title_strip_visible(win, &[work]), "border {border}");
            assert!(maximized_on_screen(win, &[work]), "border {border}");
        }
        // Maximized on a side monitor with a top taskbar
        // offset: still home.
        let side = Rect::new(1920, 48, 1920, 992);
        assert!(maximized_on_screen(
            Rect::new(1912, 40, 1936, 1008),
            &[work, side]
        ));
        // Its monitor is gone: the strip intersects no work
        // area, so it is stranded and rescue may restore it.
        assert!(!maximized_on_screen(
            Rect::new(5000, -8, 1936, 1056),
            &[work]
        ));
        assert!(!maximized_on_screen(
            Rect::new(-8, -2000, 1936, 1056),
            &[work]
        ));
        // A sliver of strip under 160px is not grabbable,
        // and no work areas / no window is never home.
        assert!(!maximized_on_screen(
            Rect::new(1920 - 159, -8, 1936, 1056),
            &[work]
        ));
        assert!(!maximized_on_screen(Rect::new(0, 0, 1920, 1040), &[]));
        assert!(!maximized_on_screen(Rect::new(0, 0, 0, 1040), &[work]));
    }

    #[test]
    fn a_window_fully_off_any_side_comes_back_centred() {
        let work = Rect::new(0, 0, 1920, 1040);
        let centred = Rect::new(440, 180, 1040, 680);
        // Left, right, top, bottom: no overlap at all, so
        // there is no position worth preserving — centre it.
        for win in [
            Rect::new(-2000, 100, 1040, 680),
            Rect::new(3000, 100, 1040, 680),
            Rect::new(100, -1000, 1040, 680),
            Rect::new(100, 2000, 1040, 680),
            Rect::new(-32000, -32000, 1040, 680),
        ] {
            assert_eq!(clamp_window_rect(win, &[work]), centred, "{win:?}");
        }
        // Fully off past a side monitor returns on that
        // monitor (nearest centre), not the primary.
        let side = Rect::new(1920, 0, 1920, 1040);
        assert_eq!(
            clamp_window_rect(Rect::new(5000, 100, 1040, 680), &[work, side]),
            Rect::new(1920 + 440, 180, 1040, 680)
        );
        // Startup centring is the same rect, and an
        // oversized startup window shrinks to the work area.
        assert_eq!(centered_window_rect(1040, 680, work), centred);
        assert_eq!(centered_window_rect(4000, 2000, work), work);
    }

    #[test]
    fn a_partially_off_window_clamps_inside_keeping_its_size() {
        let work = Rect::new(0, 0, 1920, 1040);
        // Hanging off each side: pulled back just enough,
        // size untouched, the other axis where the user left it.
        assert_eq!(
            clamp_window_rect(Rect::new(-300, 100, 1040, 680), &[work]),
            Rect::new(0, 100, 1040, 680)
        );
        assert_eq!(
            clamp_window_rect(Rect::new(1500, 100, 1040, 680), &[work]),
            Rect::new(880, 100, 1040, 680)
        );
        assert_eq!(
            clamp_window_rect(Rect::new(100, -200, 1040, 680), &[work]),
            Rect::new(100, 0, 1040, 680)
        );
        assert_eq!(
            clamp_window_rect(Rect::new(100, 800, 1040, 680), &[work]),
            Rect::new(100, 360, 1040, 680)
        );
        // Fully inside is already home: unchanged, even
        // flush against the edges.
        let home = Rect::new(880, 360, 1040, 680);
        assert_eq!(clamp_window_rect(home, &[work]), home);
        // Partially off the side monitor clamps into the
        // monitor holding most of it, not the primary.
        let side = Rect::new(1920, 0, 1920, 1040);
        assert_eq!(
            clamp_window_rect(Rect::new(3400, 100, 1040, 680), &[work, side]),
            Rect::new(2800, 100, 1040, 680)
        );
    }

    #[test]
    fn an_oversized_window_shrinks_to_the_work_area() {
        let work = Rect::new(0, 0, 1920, 1040);
        // Wider, taller, both: shrunk to fit, then clamped.
        assert_eq!(
            clamp_window_rect(Rect::new(100, 100, 3000, 680), &[work]),
            Rect::new(0, 100, 1920, 680)
        );
        assert_eq!(
            clamp_window_rect(Rect::new(100, 100, 1040, 2000), &[work]),
            Rect::new(100, 0, 1040, 1040)
        );
        assert_eq!(
            clamp_window_rect(Rect::new(-500, -500, 3000, 2000), &[work]),
            work
        );
        // Oversized and fully off: shrunk and centred,
        // which for a work-sized window is the work area.
        assert_eq!(
            clamp_window_rect(Rect::new(5000, 100, 3000, 680), &[work]),
            Rect::new(0, 180, 1920, 680)
        );
    }

    #[test]
    fn negative_coordinate_monitors_and_work_offsets_hold() {
        // A monitor left of the primary lives at negative x;
        // a window home there is not "off-screen".
        let left = Rect::new(-1920, 0, 1920, 1040);
        let primary = Rect::new(0, 0, 1920, 1040);
        let home = Rect::new(-1500, 100, 1040, 680);
        assert!(title_strip_visible(home, &[primary, left]));
        assert_eq!(clamp_window_rect(home, &[primary, left]), home);
        // Hanging off its left edge clamps to its left edge,
        // not to x=0 on the primary.
        assert_eq!(
            clamp_window_rect(Rect::new(-2200, 100, 1040, 680), &[primary, left]),
            Rect::new(-1920, 100, 1040, 680)
        );
        // Fully off past it centres on it.
        assert_eq!(
            clamp_window_rect(Rect::new(-5000, 100, 1040, 680), &[primary, left]),
            Rect::new(-1480, 180, 1040, 680)
        );
        // A taskbar on top/left offsets the work area: the
        // clamp and the centre respect the offset, and a
        // title strip under the taskbar is not visible.
        let offset = Rect::new(64, 48, 1856, 992);
        assert!(!title_strip_visible(
            Rect::new(100, 0, 1040, 680),
            &[offset]
        ));
        assert_eq!(
            clamp_window_rect(Rect::new(0, 0, 1040, 680), &[offset]),
            Rect::new(64, 48, 1040, 680)
        );
        assert_eq!(
            centered_window_rect(1040, 680, offset),
            Rect::new(472, 204, 1040, 680)
        );
    }

    #[test]
    fn spanning_monitors_with_a_visible_title_is_left_alone() {
        let a = Rect::new(0, 0, 1920, 1040);
        let b = Rect::new(1920, 0, 1920, 1040);
        // Stretched across the seam on purpose, title
        // grabbable: rescue must not yank it onto one screen.
        let spanning = Rect::new(1500, 100, 1200, 680);
        assert_eq!(clamp_window_rect(spanning, &[a, b]), spanning);
        // Spanning but with the title sliced off the top is
        // stranded, not stretched: clamp into the monitor
        // holding most of it.
        assert_eq!(
            clamp_window_rect(Rect::new(1500, -100, 1200, 680), &[a, b]),
            Rect::new(1920, 0, 1200, 680)
        );
        // Nothing to clamp against, or nothing to clamp.
        let win = Rect::new(5000, 100, 1040, 680);
        assert_eq!(clamp_window_rect(win, &[]), win);
        assert_eq!(
            clamp_window_rect(Rect::new(0, 0, 0, 0), &[a]),
            Rect::new(0, 0, 0, 0)
        );
    }

    #[test]
    fn scroll_range() {
        assert_eq!(visible_range(500, 52, 0, 100), (0, 11));
        assert_eq!(visible_range(500, 52, 520, 100), (10, 11));
        assert_eq!(visible_range(500, 52, 0, 3), (0, 3));
        assert_eq!(max_scroll(500, 52, 3), 0);
        assert_eq!(max_scroll(500, 52, 100), 4700);
    }
}
