//! GDI drawing helpers on a memory DC. Everything the views
//! need: text in fixed slots, flat rects, icons, brand glyphs.

use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{DrawIconEx, DI_NORMAL, HICON};

use crate::core::glyph;
use crate::core::layout::Rect;

use super::theme;

pub struct Paint<'a> {
    pub hdc: HDC,
    pub fonts: &'a theme::Fonts,
}

impl<'a> Paint<'a> {
    /// GDI+ itself is started once in main; painting only
    /// borrows it.
    pub fn new(hdc: HDC, fonts: &'a theme::Fonts) -> Self {
        Self { hdc, fonts }
    }

    /// Saves the DC state so a clip can be undone with
    /// `restore`. Scrolled lists clip their rows to the list
    /// rect: the first row is shifted up by the scroll
    /// remainder and would otherwise paint over the header.
    pub fn save(&self) -> i32 {
        unsafe { SaveDC(self.hdc) }
    }

    pub fn restore(&self, state: i32) {
        unsafe {
            RestoreDC(self.hdc, state);
        }
    }

    pub fn clip(&self, r: Rect) {
        unsafe {
            IntersectClipRect(self.hdc, r.x, r.y, r.right(), r.bottom());
        }
    }

    pub fn fill(&self, r: Rect, c: COLORREF) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        unsafe {
            let brush = CreateSolidBrush(c);
            let rc = RECT {
                left: r.x,
                top: r.y,
                right: r.right(),
                bottom: r.bottom(),
            };
            FillRect(self.hdc, &rc, brush);
            DeleteObject(brush);
        }
    }

    /// Antialiased rounded rectangle, filled, with an optional
    /// 1px border. `radius` is the corner radius in pixels.
    pub fn round(&self, r: Rect, radius: i32, fill: COLORREF, border: Option<COLORREF>) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let path = round_path(
                r.x as f32,
                r.y as f32,
                r.w as f32,
                r.h as f32,
                radius as f32,
            );
            if !path.is_null() {
                let mut brush: *mut GpSolidFill = std::ptr::null_mut();
                if GdipCreateSolidFill(argb(fill, 255), &mut brush) == 0 && !brush.is_null() {
                    GdipFillPath(graphics, brush as *mut GpBrush, path);
                    GdipDeleteBrush(brush as *mut GpBrush);
                }
                GdipDeletePath(path);
            }
            if let Some(bc) = border {
                // The stroke sits half a pixel inside the box.
                let path = round_path(
                    r.x as f32 + 0.5,
                    r.y as f32 + 0.5,
                    r.w as f32 - 1.0,
                    r.h as f32 - 1.0,
                    (radius as f32 - 0.5).max(0.0),
                );
                if !path.is_null() {
                    let mut pen: *mut GpPen = std::ptr::null_mut();
                    if GdipCreatePen1(argb(bc, 255), 1.0, UnitPixel, &mut pen) == 0
                        && !pen.is_null()
                    {
                        GdipDrawPath(graphics, pen, path);
                        GdipDeletePen(pen);
                    }
                    GdipDeletePath(path);
                }
            }
            GdipDeleteGraphics(graphics);
        }
    }

    /// Stroke-only rounded rect (keyboard focus ring): the
    /// control underneath stays visible.
    pub fn outline(&self, r: Rect, radius: i32, c: COLORREF) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let path = round_path(
                r.x as f32 + 0.5,
                r.y as f32 + 0.5,
                r.w as f32 - 1.0,
                r.h as f32 - 1.0,
                (radius as f32 - 0.5).max(0.0),
            );
            if !path.is_null() {
                let mut pen: *mut GpPen = std::ptr::null_mut();
                if GdipCreatePen1(argb(c, 255), 1.5, UnitPixel, &mut pen) == 0 && !pen.is_null() {
                    GdipDrawPath(graphics, pen, path);
                    GdipDeletePen(pen);
                }
                GdipDeletePath(path);
            }
            GdipDeleteGraphics(graphics);
        }
    }

    /// A filled polygon at the given alpha (graph areas).
    pub fn area_aa(&self, pts: &[(i32, i32)], c: COLORREF, alpha: u8) {
        if pts.len() < 3 {
            return;
        }
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb(c, alpha), &mut brush) == 0 && !brush.is_null() {
                let v: Vec<PointF> = pts
                    .iter()
                    .map(|&(x, y)| PointF {
                        X: x as f32,
                        Y: y as f32,
                    })
                    .collect();
                GdipFillPolygon(
                    graphics,
                    brush as *mut GpBrush,
                    v.as_ptr(),
                    v.len() as i32,
                    FillModeAlternate,
                );
                GdipDeleteBrush(brush as *mut GpBrush);
            }
            GdipDeleteGraphics(graphics);
        }
    }

    /// Width of a string in pixels in the given font.
    pub fn text_width(&self, s: &str, f: HFONT) -> i32 {
        if s.is_empty() {
            return 0;
        }
        let w: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let of = SelectObject(self.hdc, f);
            let mut sz = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(self.hdc, w.as_ptr(), w.len() as i32, &mut sz);
            SelectObject(self.hdc, of);
            sz.cx
        }
    }

    pub fn line(&self, x0: i32, y0: i32, x1: i32, y1: i32, c: COLORREF) {
        self.line_pen(x0, y0, x1, y1, 1, PS_SOLID as u32, c);
    }

    /// A 1px dashed line, for reference baselines.
    pub fn dash_line(&self, x0: i32, y0: i32, x1: i32, y1: i32, c: COLORREF) {
        self.line_pen(x0, y0, x1, y1, 1, PS_DASH as u32, c);
    }

    #[allow(clippy::too_many_arguments)]
    fn line_pen(&self, x0: i32, y0: i32, x1: i32, y1: i32, w: i32, style: u32, c: COLORREF) {
        unsafe {
            let pen = CreatePen(style as i32, w, c);
            let op = SelectObject(self.hdc, pen);
            MoveToEx(self.hdc, x0, y0, std::ptr::null_mut());
            LineTo(self.hdc, x1, y1);
            SelectObject(self.hdc, op);
            DeleteObject(pen);
        }
    }

    fn select_font(&self, f: HFONT) -> HFONT {
        unsafe { SelectObject(self.hdc, f) }
    }

    /// Left-aligned text, ellipsized, vertically centered.
    pub fn text(&self, r: Rect, s: &str, f: HFONT, c: COLORREF) {
        self.text_align(
            r,
            s,
            f,
            c,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }

    /// Wrapped multi-line text, top-aligned. For the confirm
    /// subject: the user must see the whole thing being
    /// destroyed, not one ellipsized line of it. The caller
    /// sizes the rect with text_wrap_height so nothing
    /// clips; the ellipsis only marks the last line if a
    /// clamped panel still cannot hold it all, instead of
    /// cutting mid-glyph.
    pub fn text_wrap(&self, r: Rect, s: &str, f: HFONT, c: COLORREF) {
        self.text_align(
            r,
            s,
            f,
            c,
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    /// Height the wrapped text needs at width `w`, measured
    /// with DT_CALCRECT the way text_wrap_mid measures.
    pub fn text_wrap_height(&self, w: i32, s: &str, f: HFONT) -> i32 {
        if w <= 0 || s.is_empty() {
            return 0;
        }
        let text: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let of = self.select_font(f);
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: 0,
            };
            let h = DrawTextW(
                self.hdc,
                text.as_ptr(),
                text.len() as i32,
                &mut rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
            );
            SelectObject(self.hdc, of);
            h
        }
    }

    /// Right-aligned text in a fixed slot: digits never move.
    /// Overflow ellipsizes instead of clipping the left edge —
    /// a long failure reason once read "iled: this adapter…".
    pub fn text_right(&self, r: Rect, s: &str, f: HFONT, c: COLORREF) {
        self.text_align(
            r,
            s,
            f,
            c,
            DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    /// Wrapped text, vertically centered in its rect (banner).
    /// DT_VCENTER only works with DT_SINGLELINE, so combining
    /// it with DT_WORDBREAK silently top-aligned the banner;
    /// measure the wrapped height with DT_CALCRECT and center
    /// that box instead.
    pub fn text_wrap_mid(&self, r: Rect, s: &str, f: HFONT, c: COLORREF) {
        if r.w <= 0 || r.h <= 0 || s.is_empty() {
            return;
        }
        let w: Vec<u16> = s.encode_utf16().collect();
        let measured = unsafe {
            let of = self.select_font(f);
            let mut rc = RECT {
                left: r.x,
                top: r.y,
                right: r.right(),
                bottom: r.bottom(),
            };
            let h = DrawTextW(
                self.hdc,
                w.as_ptr(),
                w.len() as i32,
                &mut rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
            );
            SelectObject(self.hdc, of);
            h
        };
        self.text_align(
            r.vcentered(measured),
            s,
            f,
            c,
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    pub fn text_center(&self, r: Rect, s: &str, f: HFONT, c: COLORREF) {
        self.text_align(
            r,
            s,
            f,
            c,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    fn text_align(&self, r: Rect, s: &str, f: HFONT, c: COLORREF, flags: u32) {
        // An empty string draws nothing — and its buffer
        // pointer is the dangling address 2, which DrawTextW
        // dereferences even at length 0. That was the Game
        // Boost crash: the rows' toggles carry an empty label,
        // and at scales where the label slot is at least 1 px
        // wide this call went through with pointer 2.
        if r.w <= 0 || r.h <= 0 || s.is_empty() {
            return;
        }
        let w: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            let of = self.select_font(f);
            SetTextColor(self.hdc, c);
            SetBkMode(self.hdc, TRANSPARENT as i32);
            let mut rc = RECT {
                left: r.x,
                top: r.y,
                right: r.right(),
                bottom: r.bottom(),
            };
            DrawTextW(self.hdc, w.as_ptr(), w.len() as i32, &mut rc, flags);
            SelectObject(self.hdc, of);
        }
    }

    pub fn icon(&self, r: Rect, h: HICON) {
        if !h.is_null() {
            unsafe {
                DrawIconEx(
                    self.hdc,
                    r.x,
                    r.y,
                    h,
                    r.w,
                    r.h,
                    0,
                    std::ptr::null_mut(),
                    DI_NORMAL,
                )
            };
        }
    }

    pub fn dot(&self, cx: i32, cy: i32, rad: i32, c: COLORREF) {
        self.dot_rect(Rect::new(cx - rad, cy - rad, rad * 2, rad * 2), c);
    }

    /// An ellipse filling its bounding rect exactly. The
    /// switch knob needs this form: at odd track heights
    /// its diameter is odd, which a center-plus-radius
    /// pair cannot express without shifting it a pixel.
    pub fn dot_rect(&self, r: Rect, c: COLORREF) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb(c, 255), &mut brush) == 0 && !brush.is_null() {
                GdipFillEllipse(
                    graphics,
                    brush as *mut GpBrush,
                    r.x as f32,
                    r.y as f32,
                    r.w as f32,
                    r.h as f32,
                );
                GdipDeleteBrush(brush as *mut GpBrush);
            }
            GdipDeleteGraphics(graphics);
        }
    }

    /// Antialiased polyline through GDI+, for the graphs:
    /// GDI pens alias hard on diagonals, these stay smooth at
    /// any zoom.
    pub fn polyline_aa(&self, pts: &[(i32, i32)], c: COLORREF, w: f32) {
        if pts.len() < 2 {
            return;
        }
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let mut pen: *mut GpPen = std::ptr::null_mut();
            if GdipCreatePen1(argb(c, 255), w, UnitPixel, &mut pen) == 0 && !pen.is_null() {
                GdipSetPenLineJoin(pen, LineJoinRound);
                let v: Vec<PointF> = pts
                    .iter()
                    .map(|&(x, y)| PointF {
                        X: x as f32,
                        Y: y as f32,
                    })
                    .collect();
                GdipDrawLines(graphics, pen, v.as_ptr(), v.len() as i32);
                GdipDeletePen(pen);
            }
            GdipDeleteGraphics(graphics);
        }
    }

    /// A brand glyph from SVG path data, antialiased, centered
    /// in the rect at the given size.
    pub fn glyph(&self, r: Rect, path: &str, size: i32, c: COLORREF) {
        let paths = glyph::parse(path);
        let (x0, y0, x1, y1) = glyph::bounds(&paths);
        let span = (x1 - x0).max(y1 - y0).max(0.001);
        let scale = size as f32 / span;
        let ox = r.x as f32 + (r.w as f32 - span * scale) / 2.0 - x0 * scale;
        let oy = r.y as f32 + (r.h as f32 - span * scale) / 2.0 - y0 * scale;
        unsafe {
            let graphics = aa_graphics(self.hdc);
            if graphics.is_null() {
                return;
            }
            let mut brush: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(argb(c, 255), &mut brush) != 0 || brush.is_null() {
                GdipDeleteGraphics(graphics);
                return;
            }
            // Every subpath goes into ONE path, filled once.
            // Filling subpaths one by one paints a nested
            // subpath solid — the Telegram plane inside its
            // circle became invisible and the logo read as a
            // plain disc. In one alternate-fill path, a nested
            // subpath is a cut-out, as the icon is drawn.
            let mut pathobj: *mut GpPath = std::ptr::null_mut();
            if GdipCreatePath(FillModeAlternate, &mut pathobj) == 0 && !pathobj.is_null() {
                for sub in &paths {
                    if sub.len() < 3 {
                        continue;
                    }
                    let pts: Vec<PointF> = sub
                        .iter()
                        .map(|&(x, y)| PointF {
                            X: ox + x * scale,
                            Y: oy + y * scale,
                        })
                        .collect();
                    GdipAddPathPolygon(pathobj, pts.as_ptr(), pts.len() as i32);
                }
                GdipFillPath(graphics, brush as *mut GpBrush, pathobj);
                GdipDeletePath(pathobj);
            }
            GdipDeleteBrush(brush as *mut GpBrush);
            GdipDeleteGraphics(graphics);
        }
    }
}

/// A GDI+ surface with the one pixel convention every shape
/// here uses: antialiased, pixel centers at half-integer
/// coordinates (PixelOffsetModeHalf), so an integer rect
/// covers whole pixels. The graph area, graph line and brand
/// glyphs once skipped the offset and sat half a pixel off
/// the rounded rects and dots they share the screen with;
/// routing every shape through here keeps them aligned.
/// Null on failure; the caller deletes it.
unsafe fn aa_graphics(hdc: HDC) -> *mut GpGraphics {
    unsafe {
        let mut graphics: *mut GpGraphics = std::ptr::null_mut();
        if GdipCreateFromHDC(hdc, &mut graphics) != 0 || graphics.is_null() {
            return std::ptr::null_mut();
        }
        GdipSetSmoothingMode(graphics, SmoothingModeAntiAlias);
        GdipSetPixelOffsetMode(graphics, PixelOffsetModeHalf);
        graphics
    }
}

/// COLORREF (0x00BBGGRR) to GDI+ ARGB with the given alpha.
fn argb(c: COLORREF, alpha: u8) -> u32 {
    ((alpha as u32) << 24) | ((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff)
}

/// A rounded-rectangle path; the caller deletes it. Null on
/// failure.
unsafe fn round_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> *mut GpPath {
    let mut path: *mut GpPath = std::ptr::null_mut();
    unsafe {
        if GdipCreatePath(FillModeAlternate, &mut path) != 0 || path.is_null() {
            return std::ptr::null_mut();
        }
        let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
        if r < 0.5 {
            GdipAddPathRectangle(path, x, y, w, h);
        } else {
            let d = r * 2.0;
            GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
            GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
            GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
            GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
            GdipClosePathFigure(path);
        }
    }
    path
}

// Brand glyph outlines (Simple Icons, CC0).
pub const TELEGRAM_PATH: &str = "M11.944 0A12 12 0 0 0 0 12a12 12 0 0 0 12 12 12 12 0 0 0 12-12A12 12 0 0 0 12 0a12 12 0 0 0-.056 0zm4.962 7.224c.1-.002.321.023.465.14a.506.506 0 0 1 .171.325c.016.093.036.306.02.472-.18 1.898-.962 6.502-1.36 8.627-.168.9-.499 1.201-.82 1.23-.696.065-1.225-.46-1.9-.902-1.056-.693-1.653-1.124-2.678-1.8-1.185-.78-.417-1.21.258-1.91.177-.184 3.247-2.977 3.307-3.23.007-.032.014-.15-.056-.212s-.174-.041-.249-.024c-.106.024-1.793 1.14-5.061 3.345-.48.33-.913.49-1.302.48-.428-.008-1.252-.241-1.865-.44-.752-.245-1.349-.374-1.297-.789.027-.216.325-.437.893-.663 3.498-1.524 5.83-2.529 6.998-3.014 3.332-1.386 4.025-1.627 4.476-1.635z";
pub const GITHUB_PATH: &str = "M12 .297c-6.63 0-12 5.373-12 12 0 5.303 3.438 9.8 8.205 11.385.6.113.82-.258.82-.577 0-.285-.01-1.04-.015-2.04-3.338.724-4.042-1.61-4.042-1.61C4.422 18.07 3.633 17.7 3.633 17.7c-1.087-.744.084-.729.084-.729 1.205.084 1.838 1.236 1.838 1.236 1.07 1.835 2.809 1.305 3.495.998.108-.776.417-1.305.76-1.605-2.665-.3-5.466-1.332-5.466-5.93 0-1.31.465-2.38 1.235-3.22-.135-.303-.54-1.523.105-3.176 0 0 1.005-.322 3.3 1.23.96-.267 1.98-.399 3-.405 1.02.006 2.04.138 3 .405 2.28-1.552 3.285-1.23 3.285-1.23.645 1.653.24 2.873.12 3.176.765.84 1.23 1.91 1.23 3.22 0 4.61-2.805 5.625-5.475 5.92.42.36.81 1.096.81 2.22 0 1.606-.015 2.896-.015 3.286 0 .315.21.69.825.57C20.565 22.092 24 17.592 24 12.297c0-6.627-5.373-12-12-12";
