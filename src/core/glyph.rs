//! Tiny SVG path reader for the two footer brand glyphs.
//! Supports M L H V C S Q T A Z (absolute and relative) and
//! flattens curves to polylines. Pure math, no rendering here.

pub type Pt = (f32, f32);

#[derive(Default)]
struct Cursor {
    x: f32,
    y: f32,
    start: Pt,
    last_ctrl: Option<Pt>,
    last_quad: Option<Pt>,
}

/// Parse a path into closed/open polylines.
pub fn parse(d: &str) -> Vec<Vec<Pt>> {
    let toks = tokenize(d);
    let mut out: Vec<Vec<Pt>> = Vec::new();
    let mut cur: Vec<Pt> = Vec::new();
    let mut c = Cursor::default();
    let mut i = 0;
    let mut cmd = ' ';
    while i < toks.len() {
        if let Tok::Cmd(ch) = toks[i] {
            cmd = ch;
            i += 1;
            if cmd == 'Z' || cmd == 'z' {
                if !cur.is_empty() {
                    cur.push(c.start);
                    out.push(std::mem::take(&mut cur));
                }
                c.x = c.start.0;
                c.y = c.start.1;
                c.last_ctrl = None;
                c.last_quad = None;
                continue;
            }
        }
        if cmd == ' ' {
            break;
        }
        let rel = cmd.is_lowercase();
        let (bx, by) = if rel { (c.x, c.y) } else { (0.0, 0.0) };
        let num = |j: &mut usize| -> f32 {
            let v = match toks.get(*j) {
                Some(Tok::Num(v)) => *v,
                _ => 0.0,
            };
            *j += 1;
            v
        };
        match cmd.to_ascii_uppercase() {
            'M' => {
                let x = bx + num(&mut i);
                let y = by + num(&mut i);
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                c.start = (x, y);
                c.x = x;
                c.y = y;
                cur.push((x, y));
                cmd = if rel { 'l' } else { 'L' };
                c.last_ctrl = None;
                c.last_quad = None;
            }
            'L' => {
                let x = bx + num(&mut i);
                let y = by + num(&mut i);
                cur.push((x, y));
                c.x = x;
                c.y = y;
                c.last_ctrl = None;
                c.last_quad = None;
            }
            'H' => {
                let x = bx + num(&mut i);
                cur.push((x, c.y));
                c.x = x;
                c.last_ctrl = None;
                c.last_quad = None;
            }
            'V' => {
                let y = by + num(&mut i);
                cur.push((c.x, y));
                c.y = y;
                c.last_ctrl = None;
                c.last_quad = None;
            }
            'C' | 'S' => {
                let (p1, p2) = if cmd.eq_ignore_ascii_case(&'C') {
                    (
                        (bx + num(&mut i), by + num(&mut i)),
                        (bx + num(&mut i), by + num(&mut i)),
                    )
                } else {
                    let p1 = match c.last_ctrl {
                        Some(p) => (2.0 * c.x - p.0, 2.0 * c.y - p.1),
                        None => (c.x, c.y),
                    };
                    (p1, (bx + num(&mut i), by + num(&mut i)))
                };
                let end = (bx + num(&mut i), by + num(&mut i));
                cubic(&mut cur, (c.x, c.y), p1, p2, end);
                c.last_ctrl = Some(p2);
                c.last_quad = None;
                c.x = end.0;
                c.y = end.1;
            }
            'Q' | 'T' => {
                let ctrl = if cmd.eq_ignore_ascii_case(&'Q') {
                    (bx + num(&mut i), by + num(&mut i))
                } else {
                    match c.last_quad {
                        Some(p) => (2.0 * c.x - p.0, 2.0 * c.y - p.1),
                        None => (c.x, c.y),
                    }
                };
                let end = (bx + num(&mut i), by + num(&mut i));
                quad(&mut cur, (c.x, c.y), ctrl, end);
                c.last_quad = Some(ctrl);
                c.last_ctrl = None;
                c.x = end.0;
                c.y = end.1;
            }
            'A' => {
                let rx = num(&mut i);
                let ry = num(&mut i);
                let rot = num(&mut i);
                let large = num(&mut i) != 0.0;
                let sweep = num(&mut i) != 0.0;
                let end = (bx + num(&mut i), by + num(&mut i));
                arc(&mut cur, (c.x, c.y), end, rx, ry, rot, large, sweep);
                c.x = end.0;
                c.y = end.1;
                c.last_ctrl = None;
                c.last_quad = None;
            }
            _ => {
                i += 1;
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

enum Tok {
    Cmd(char),
    Num(f32),
}

fn tokenize(d: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let b: Vec<char> = d.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if ch.is_ascii_alphabetic() {
            out.push(Tok::Cmd(ch));
            i += 1;
        } else if ch == '-' || ch == '+' || ch == '.' || ch.is_ascii_digit() {
            let start = i;
            if ch == '-' || ch == '+' {
                i += 1;
            }
            let mut dots = 0;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == '.') {
                if b[i] == '.' {
                    dots += 1;
                    if dots > 1 {
                        break;
                    }
                }
                i += 1;
            }
            if i < b.len() && (b[i] == 'e' || b[i] == 'E') {
                i += 1;
                if i < b.len() && (b[i] == '-' || b[i] == '+') {
                    i += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let s: String = b[start..i].iter().collect();
            out.push(Tok::Num(s.parse().unwrap_or(0.0)));
            if i == start {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn cubic(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, p3: Pt) {
    // Adaptive flattening by chord error estimate.
    fn rec(out: &mut Vec<Pt>, p0: Pt, p1: Pt, p2: Pt, p3: Pt, depth: u32) {
        let dx = p3.0 - p0.0;
        let dy = p3.1 - p0.1;
        let d1 = ((p1.0 - p3.0) * dy - (p1.1 - p3.1) * dx).abs();
        let d2 = ((p2.0 - p3.0) * dy - (p2.1 - p3.1) * dx).abs();
        let dd = d1 + d2;
        if depth >= 12 || dd * dd <= 0.01 * (dx * dx + dy * dy) {
            out.push(p3);
            return;
        }
        let mid = |a: Pt, b: Pt| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
        let p01 = mid(p0, p1);
        let p12 = mid(p1, p2);
        let p23 = mid(p2, p3);
        let p012 = mid(p01, p12);
        let p123 = mid(p12, p23);
        let p0123 = mid(p012, p123);
        rec(out, p0, p01, p012, p0123, depth + 1);
        rec(out, p0123, p123, p23, p3, depth + 1);
    }
    rec(out, p0, p1, p2, p3, 0);
}

fn quad(out: &mut Vec<Pt>, p0: Pt, c: Pt, p2: Pt) {
    let c1 = (
        p0.0 + 2.0 / 3.0 * (c.0 - p0.0),
        p0.1 + 2.0 / 3.0 * (c.1 - p0.1),
    );
    let c2 = (
        p2.0 + 2.0 / 3.0 * (c.0 - p2.0),
        p2.1 + 2.0 / 3.0 * (c.1 - p2.1),
    );
    cubic(out, p0, c1, c2, p2);
}

#[allow(clippy::too_many_arguments)]
fn arc(
    out: &mut Vec<Pt>,
    p0: Pt,
    p1: Pt,
    rx: f32,
    ry: f32,
    rot_deg: f32,
    large: bool,
    sweep: bool,
) {
    if rx <= 0.0 || ry <= 0.0 || (p0 == p1) {
        out.push(p1);
        return;
    }
    let phi = rot_deg.to_radians();
    let (sp, cp) = phi.sin_cos();
    let dx = (p0.0 - p1.0) / 2.0;
    let dy = (p0.1 - p1.1) / 2.0;
    let x1p = cp * dx + sp * dy;
    let y1p = -sp * dx + cp * dy;
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    let lam = x1p * x1p / (rx * rx) + y1p * y1p / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let co = if den == 0.0 { 0.0 } else { (num / den).sqrt() };
    let co = if large == sweep { -co } else { co };
    let cxp = co * rx * y1p / ry;
    let cyp = -co * ry * x1p / rx;
    let cx = cp * cxp - sp * cyp + (p0.0 + p1.0) / 2.0;
    let cy = sp * cxp + cp * cyp + (p0.1 + p1.1) / 2.0;
    let ang = |ux: f32, uy: f32, vx: f32, vy: f32| {
        let dot = ux * vx + uy * vy;
        let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt();
        let a = if len == 0.0 {
            0.0
        } else {
            (dot / len).clamp(-1.0, 1.0).acos()
        };
        if ux * vy - uy * vx < 0.0 {
            -a
        } else {
            a
        }
    };
    let theta1 = ang(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dtheta = ang(
        (x1p - cxp) / rx,
        (y1p - cyp) / ry,
        (-x1p - cxp) / rx,
        (-y1p - cyp) / ry,
    );
    if !sweep && dtheta > 0.0 {
        dtheta -= std::f32::consts::TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += std::f32::consts::TAU;
    }
    let segs = ((dtheta.abs() / (std::f32::consts::FRAC_PI_2)).ceil() as usize).max(1);
    let delta = dtheta / segs as f32;
    let t = (4.0 / 3.0) * (delta / 4.0).tan();
    let mut th = theta1;
    let mut prev = p0;
    for _ in 0..segs {
        let (s1, c1) = th.sin_cos();
        let th2 = th + delta;
        let (s2, c2) = th2.sin_cos();
        let ep = |c: f32, s: f32| {
            (
                cx + cp * rx * c - sp * ry * s,
                cy + sp * rx * c + cp * ry * s,
            )
        };
        let e1 = ep(c1, s1);
        let e2 = ep(c2, s2);
        let d1 = (-cp * rx * s1 - sp * ry * c1, -sp * rx * s1 + cp * ry * c1);
        let d2 = (-cp * rx * s2 - sp * ry * c2, -sp * rx * s2 + cp * ry * c2);
        let ctrl1 = (e1.0 + t * d1.0, e1.1 + t * d1.1);
        let ctrl2 = (e2.0 - t * d2.0, e2.1 - t * d2.1);
        cubic(out, prev, ctrl1, ctrl2, e2);
        prev = e2;
        th = th2;
    }
    out.push(p1);
}

/// Axis-aligned bounds of parsed subpaths.
pub fn bounds(paths: &[Vec<Pt>]) -> (f32, f32, f32, f32) {
    let mut min = (f32::MAX, f32::MAX);
    let mut max = (f32::MIN, f32::MIN);
    for p in paths.iter().flatten() {
        min.0 = min.0.min(p.0);
        min.1 = min.1.min(p.1);
        max.0 = max.0.max(p.0);
        max.1 = max.1.max(p.1);
    }
    (min.0, min.1, max.0, max.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square() {
        let p = parse("M0 0 H10 V10 H0 Z");
        assert_eq!(p.len(), 1);
        assert_eq!(bounds(&p), (0.0, 0.0, 10.0, 10.0));
        assert_eq!(p[0].first(), p[0].last());
    }

    #[test]
    fn relative_and_implicit() {
        let p = parse("m1 1 l2 0 0 2 -2 0 z");
        assert_eq!(bounds(&p), (1.0, 1.0, 3.0, 3.0));
    }

    #[test]
    fn circle_arc_bounds() {
        let p = parse(
            "M12 0 A12 12 0 0 0 0 12 A12 12 0 0 0 12 24 A12 12 0 0 0 24 12 A12 12 0 0 0 12 0 Z",
        );
        let (x0, y0, x1, y1) = bounds(&p);
        assert!(x0 > -0.1 && y0 > -0.1);
        assert!((x1 - 24.0).abs() < 0.1 && (y1 - 24.0).abs() < 0.1);
    }

    #[test]
    fn compact_decimals() {
        // ".5.5" is two numbers: 0.5 and 0.5
        let p = parse("M.5.5L1.5.5");
        assert_eq!(p[0][0], (0.5, 0.5));
        assert_eq!(p[0][1], (1.5, 0.5));
    }

    #[test]
    fn telegram_is_two_subpaths() {
        // The real footer glyph: a circle (two arcs) plus the
        // plane as a second subpath nested inside it. The
        // renderer must fill both as one path so the plane
        // stays a cut-out.
        let d = "M11.944 0A12 12 0 0 0 0 12a12 12 0 0 0 12 12 12 12 0 0 0 12-12A12 12 0 0 0 12 0a12 12 0 0 0-.056 0zm4.962 7.224c.1-.002.321.023.465.14a.506.506 0 0 1 .171.325c.016.093.036.306.02.472-.18 1.898-.962 6.502-1.36 8.627-.168.9-.499 1.201-.82 1.23-.696.065-1.225-.46-1.9-.902-1.056-.693-1.653-1.124-2.678-1.8-1.185-.78-.417-1.21.258-1.91.177-.184 3.247-2.977 3.307-3.23.007-.032.014-.15-.056-.212s-.174-.041-.249-.024c-.106.024-1.793 1.14-5.061 3.345-.48.33-.913.49-1.302.48-.428-.008-1.252-.241-1.865-.44-.752-.245-1.349-.374-1.297-.789.027-.216.325-.437.893-.663 3.498-1.524 5.83-2.529 6.998-3.014 3.332-1.386 4.025-1.627 4.476-1.635z";
        let p = parse(d);
        assert_eq!(p.len(), 2, "circle + plane subpaths");
        let (x0, y0, x1, y1) = bounds(&p);
        assert!(
            x0.abs() < 0.15 && y0.abs() < 0.15,
            "starts at origin: {x0},{y0}"
        );
        assert!(
            (x1 - 24.0).abs() < 0.15 && (y1 - 24.0).abs() < 0.15,
            "24x24 box: {x1},{y1}"
        );
        // The plane sits fully inside the circle's box.
        let (px0, py0, px1, py1) = bounds(&p[1..]);
        assert!(
            px0 > x0 && py0 > y0 && px1 < x1 && py1 < y1,
            "plane nested: {px0},{py0},{px1},{py1}"
        );
    }

    #[test]
    fn smooth_cubic() {
        let p = parse("M0 0 C1 1 2 1 3 0 S5 -1 6 0");
        assert!(p[0].len() > 4);
        assert_eq!(p[0].last().unwrap().0, 6.0);
    }
}
