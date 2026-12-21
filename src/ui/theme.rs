//! Colors and fonts. A quiet dark palette with one accent:
//! surfaces step up in lightness (BG < SURFACE < SURFACE_HI),
//! color is spent only on state (active, warning, error) and
//! on the two traffic directions.

use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::Graphics::Gdi::*;

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

// Surfaces, darkest to lightest.
pub const BG: COLORREF = rgb(17, 18, 22);
pub const SURFACE: COLORREF = rgb(24, 26, 31);
pub const SURFACE_HI: COLORREF = rgb(32, 35, 42);

// Hairlines.
pub const BORDER: COLORREF = rgb(40, 43, 51);
pub const BORDER_HI: COLORREF = rgb(60, 64, 76);

// Text.
pub const TEXT: COLORREF = rgb(236, 238, 243);
pub const MUTED: COLORREF = rgb(152, 158, 171);
/// Lifted from rgb(100,106,120): 3.45:1 on the background was
/// below readable for the small text it carries; this is ~4.6:1
/// and still clearly quieter than MUTED.
pub const FAINT: COLORREF = rgb(128, 134, 148);

// Accent.
pub const ACCENT: COLORREF = rgb(124, 106, 255);
pub const ACCENT_SOFT: COLORREF = rgb(184, 174, 255);
pub const ACCENT_BG: COLORREF = rgb(39, 35, 72);

// Semantics.
pub const GOOD: COLORREF = rgb(76, 211, 150);
pub const WARN: COLORREF = rgb(242, 192, 84);
pub const BAD: COLORREF = rgb(242, 108, 108);
pub const BAD_BG: COLORREF = rgb(66, 31, 35);

// Traffic directions.
pub const DOWN_C: COLORREF = rgb(98, 182, 255);
pub const UP_C: COLORREF = rgb(178, 162, 255);

pub struct Fonts {
    pub text: HFONT,   // 13 regular
    pub strong: HFONT, // 13 semibold
    pub small: HFONT,  // 11.5 regular
    pub title: HFONT,  // 15 semibold
    pub word: HFONT,   // 19 bold
    pub num: HFONT,    // 13 tabular
    pub num_big: HFONT, // 18 tabular semibold
    pub hero: HFONT,   // 40 tabular light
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
            for f in [self.text, self.strong, self.small, self.title, self.word, self.num, self.num_big, self.hero] {
                DeleteObject(f);
            }
        }
    }
}
