//! The UI palette as plain sRGB triples, kept in the pure
//! core so its contrast is unit-tested on any host. The
//! Win32 theme turns these into COLORREFs; nothing else
//! defines a color.
//!
//! Every text color clears WCAG 2.1 AA for normal text
//! (4.5:1) on every surface it can sit on, hover included;
//! the accent is never text, so it is held to the 3:1
//! non-text floor (focus ring, lines, fills).

pub type Rgb = (u8, u8, u8);

// Surfaces, darkest to lightest.
pub const BG: Rgb = (17, 18, 22);
pub const SURFACE: Rgb = (24, 26, 31);
pub const SURFACE_HI: Rgb = (32, 35, 42);

// Hairlines.
pub const BORDER: Rgb = (40, 43, 51);
pub const BORDER_HI: Rgb = (60, 64, 76);

// Text.
pub const TEXT: Rgb = (236, 238, 243);
pub const MUTED: Rgb = (152, 158, 171);
/// The quietest text. Sized by the lightest surface it sits
/// on (a hovered card, SURFACE_HI): 4.67:1 there, still
/// clearly quieter than MUTED at 5.85:1.
pub const FAINT: Rgb = (134, 140, 154);

// Accent.
pub const ACCENT: Rgb = (124, 106, 255);
pub const ACCENT_SOFT: Rgb = (184, 174, 255);
pub const ACCENT_BG: Rgb = (39, 35, 72);
/// The quiet accent for data marks that are not today /
/// not active (the Usage day bars). ACCENT_BG measured
/// 1.18:1 on the card — the bars were nearly invisible,
/// so the shape of the month could not be read. This
/// clears the 3:1 non-text floor on SURFACE (3.11:1)
/// while staying clearly dimmer than ACCENT at 4.45:1,
/// so today still stands out.
pub const ACCENT_DIM: Rgb = (100, 86, 205);

// Semantics.
pub const GOOD: Rgb = (76, 211, 150);
pub const WARN: Rgb = (242, 192, 84);
pub const BAD: Rgb = (242, 108, 108);
pub const BAD_BG: Rgb = (66, 31, 35);

// Traffic directions.
pub const DOWN_C: Rgb = (98, 182, 255);
pub const UP_C: Rgb = (178, 162, 255);

#[cfg(test)]
/// WCAG relative luminance of an sRGB color.
pub fn luminance((r, g, b): Rgb) -> f64 {
    fn lin(v: u8) -> f64 {
        let v = v as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

#[cfg(test)]
/// WCAG contrast ratio, 1.0 (same) to 21.0 (black/white).
pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_text_color_clears_aa_on_every_surface() {
        // Formula anchors: black/white is exactly 21, a color
        // against itself exactly 1.
        assert!((contrast((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 1e-9);
        assert_eq!(contrast(FAINT, FAINT), 1.0);
        // The proven gap: the old FAINT (128, 134, 148) on a
        // hovered card measured 4.31:1, under the 4.5 floor
        // for the small hint text drawn there.
        assert!(contrast((128, 134, 148), SURFACE_HI) < 4.5);
        for fg in [
            TEXT,
            MUTED,
            FAINT,
            ACCENT_SOFT,
            GOOD,
            WARN,
            BAD,
            DOWN_C,
            UP_C,
        ] {
            for bg in [BG, SURFACE, SURFACE_HI] {
                let ratio = contrast(fg, bg);
                assert!(ratio >= 4.5, "{fg:?} on {bg:?} is {ratio:.2}:1");
            }
        }
        // Text on its own tinted fill, and the accent as a
        // non-text mark (focus ring, lines) at the 3:1 floor.
        assert!(contrast(ACCENT_SOFT, ACCENT_BG) >= 4.5);
        assert!(contrast(BAD, BAD_BG) >= 4.5);
        for bg in [BG, SURFACE, SURFACE_HI] {
            assert!(contrast(ACCENT, bg) >= 3.0);
        }
        // Every other painted non-text pair at the same
        // floor: the switch knob on its track (on, off,
        // hovered, dimmed), the scrollbar thumb on its
        // track, the status and banner dots, the graph
        // lines, and the Usage day bars — the proven gap
        // was ACCENT_BG bars at 1.18:1 on the card.
        assert!(contrast(ACCENT_BG, SURFACE) < 3.0);
        assert!(contrast(ACCENT_DIM, SURFACE) >= 3.0);
        assert!(contrast(ACCENT_DIM, SURFACE) < contrast(ACCENT, SURFACE));
        for (fg, bg) in [
            (TEXT, ACCENT),       // knob, switch on
            (MUTED, BORDER),      // knob, switch off
            (TEXT, BORDER_HI),    // knob, switch hovered
            (FAINT, BORDER),      // knob, switch dimmed
            (FAINT, SURFACE),     // scrollbar thumb idle
            (MUTED, SURFACE),     // scrollbar thumb hot, idle graph line
            (ACCENT, SURFACE_HI), // update dot on the hovered menu button
            (GOOD, SURFACE),      // status / drift dot
            (WARN, SURFACE),
            (BAD, SURFACE),
            (DOWN_C, BG), // spark and detail graph lines
            (UP_C, BG),
            (ACCENT_SOFT, BG),
        ] {
            let ratio = contrast(fg, bg);
            assert!(ratio >= 3.0, "{fg:?} on {bg:?} is {ratio:.2}:1");
        }
        // FAINT stays the quietest text color.
        assert!(contrast(FAINT, SURFACE_HI) < contrast(MUTED, SURFACE_HI));
    }
}
