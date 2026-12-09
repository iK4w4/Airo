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
    Frame { header, toolbar, body, status }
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
    let (limit_w, boost_w) = if rate_controls { (sc(54, s), sc(58, s)) } else { (0, 0) };
    let actions_w = boost_w + limit_w + block_w + more_w + gap * if rate_controls { 3 } else { 1 };
    let icon_w = sc(20, s);
    let name_min = sc(130, s);
    let col_gap = sc(14, s);

    let need = |slot: i32, session: i32, spark: i32| {
        let opt = |w: i32| if w > 0 { w + col_gap } else { 0 };
        pad * 2 + icon_w + sc(12, s) + name_min + col_gap + slot * 2 + col_gap + opt(session) + opt(spark) + sc(10, s) + actions_w
    };
    let candidates = [
        (sc(96, s), sc(84, s), sc(72, s)),
        (sc(80, s), sc(76, s), sc(64, s)),
        (sc(80, s), sc(76, s), 0),
        (sc(80, s), 0, 0),
        (sc(70, s), 0, 0),
    ];
    let (slot, session_w, spark_w) = candidates
        .iter()
        .copied()
        .find(|&(a, b, c)| need(a, b, c) <= body.w)
        .unwrap_or(candidates[candidates.len() - 1]);

    let mut x = body.right() - pad;
    let more = Rect::new(x - more_w, 0, more_w, bh);
    x = more.x - gap;
    let block = Rect::new(x - block_w, 0, block_w, bh);
    x = block.x;
    let limit = if rate_controls { Rect::new(x - gap - limit_w, 0, limit_w, bh) } else { Rect::new(x, 0, 0, bh) };
    x = limit.x;
    let boost = if rate_controls { Rect::new(x - gap - boost_w, 0, boost_w, bh) } else { Rect::new(x, 0, 0, bh) };
    x = boost.x - sc(10, s);
    let spark = if spark_w > 0 { Rect::new(x - col_gap - spark_w, 0, spark_w, bh) } else { Rect::new(x, 0, 0, bh) };
    x = if spark_w > 0 { spark.x } else { x };
    let session = if session_w > 0 { Rect::new(x - col_gap - session_w, 0, session_w, bh) } else { Rect::new(x, 0, 0, bh) };
    x = if session_w > 0 { session.x } else { x };
    let up = Rect::new(x - col_gap - slot, 0, slot, bh);
    let down = Rect::new(up.x - sc(4, s) - slot, 0, slot, bh);
    let icon = Rect::new(body.x + pad, 0, icon_w, icon_w);
    let name_x = icon.right() + sc(12, s);
    let name = Rect::new(name_x, 0, (down.x - col_gap - name_x).max(0), bh);
    AppsCols { icon, name, down, up, session, spark, boost, limit, block, more }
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
    let remote = Rect::new(app.right() + gap, 0, (proto.x - gap - app.right() - gap).max(0), 0);
    ConnCols { app, remote, proto, age }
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
            let f = frame((MIN_W as f32 * s) as i32, (MIN_H as f32 * s) as i32, s, true);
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
    fn scroll_range() {
        assert_eq!(visible_range(500, 52, 0, 100), (0, 11));
        assert_eq!(visible_range(500, 52, 520, 100), (10, 11));
        assert_eq!(visible_range(500, 52, 0, 3), (0, 3));
        assert_eq!(max_scroll(500, 52, 3), 0);
        assert_eq!(max_scroll(500, 52, 100), 4700);
    }
}
