//! Colors and fonts. A quiet dark palette with one accent:
//! surfaces step up in lightness (BG < SURFACE < SURFACE_HI),
//! color is spent only on state (active, warning, error) and
//! on the two traffic directions. The values live in
//! core::palette, where their contrast is unit-tested.

use crate::core::palette;
use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::Graphics::Gdi::*;

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const fn of(c: palette::Rgb) -> COLORREF {
    rgb(c.0, c.1, c.2)
}

pub const BG: COLORREF = of(palette::BG);
pub const SURFACE: COLORREF = of(palette::SURFACE);
pub const SURFACE_HI: COLORREF = of(palette::SURFACE_HI);
pub const BORDER: COLORREF = of(palette::BORDER);
pub const BORDER_HI: COLORREF = of(palette::BORDER_HI);
pub const TEXT: COLORREF = of(palette::TEXT);
pub const MUTED: COLORREF = of(palette::MUTED);
pub const FAINT: COLORREF = of(palette::FAINT);
pub const ACCENT: COLORREF = of(palette::ACCENT);
pub const ACCENT_SOFT: COLORREF = of(palette::ACCENT_SOFT);
pub const ACCENT_BG: COLORREF = of(palette::ACCENT_BG);
pub const ACCENT_DIM: COLORREF = of(palette::ACCENT_DIM);
pub const GOOD: COLORREF = of(palette::GOOD);
pub const WARN: COLORREF = of(palette::WARN);
pub const BAD: COLORREF = of(palette::BAD);
pub const BAD_BG: COLORREF = of(palette::BAD_BG);
pub const DOWN_C: COLORREF = of(palette::DOWN_C);
pub const UP_C: COLORREF = of(palette::UP_C);

pub struct Fonts {
    pub text: HFONT,    // 13 regular
    pub strong: HFONT,  // 13 semibold
    pub small: HFONT,   // 11.5 regular
    pub title: HFONT,   // 15 semibold
    pub heading: HFONT, // 14 semibold: notes sections, larger than text
    pub word: HFONT,    // 19 bold
    pub num: HFONT,     // 13 tabular
    pub num_big: HFONT, // 18 tabular semibold
    pub hero: HFONT,    // 40 tabular light
    pub scale: f32,
}

fn font(px: f32, weight: i32, face: &str) -> HFONT {
    let w: Vec<u16> = face.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        CreateFontW(
            -(px.round() as i32),
            0,
            0,
            0,
            weight,
            0u32,
            0u32,
            0u32,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            w.as_ptr(),
        )
    }
}

impl Fonts {
    pub fn new(scale: f32) -> Self {
        // Segoe UI's digits are tabular (equal width), so numbers
        // in fixed slots never jitter; Consolas is not needed.
        Self {
            text: font(13.0 * scale, 400, "Segoe UI"),
            strong: font(13.0 * scale, 600, "Segoe UI"),
            small: font(11.5 * scale, 400, "Segoe UI"),
            title: font(15.0 * scale, 600, "Segoe UI"),
            heading: font(14.0 * scale, 600, "Segoe UI"),
            word: font(19.0 * scale, 700, "Segoe UI"),
            num: font(13.0 * scale, 400, "Segoe UI"),
            num_big: font(18.0 * scale, 600, "Segoe UI"),
            hero: font(40.0 * scale, 300, "Segoe UI"),
            scale,
        }
    }

    pub fn s(&self, v: i32) -> i32 {
        (v as f32 * self.scale).round() as i32
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for f in [
                self.text,
                self.strong,
                self.small,
                self.title,
                self.heading,
                self.word,
                self.num,
                self.num_big,
                self.hero,
            ] {
                DeleteObject(f);
            }
        }
    }
}
