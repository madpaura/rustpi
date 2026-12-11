//! Accent colours: teal is the presets' own palette, every other one changes only the accent
//! family, and stays readable against what it is drawn on.

#[path = "../examples/common/harness.rs"]
#[allow(dead_code)]
mod harness;

use harness::fonts;
use vibe_gfx::Color;
use vibe_ui::*;

/// WCAG relative luminance (straight sRGB), for contrast ratios.
fn lum(c: Color) -> f64 {
    let [r, g, b, _] = c.to_rgba();
    let ch = |v: u8| {
        let v = v as f64 / 255.0;
        if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
}

fn contrast(a: Color, b: Color) -> f64 {
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

#[test]
fn teal_is_the_preset_and_others_change_only_the_accent() {
    for dark in [false, true] {
        let base = if dark { Theme::dark(fonts()) } else { Theme::light(fonts()) };
        assert_eq!(base.with_accent(0).colors, base.colors);
        // Unknown: teal.
        assert_eq!(base.with_accent(ACCENTS.len() as u8).colors, base.colors);
        for i in 1..ACCENTS.len() as u8 {
            let t = base.with_accent(i);
            let want = if dark { ACCENTS[i as usize].1 } else { ACCENTS[i as usize].0 };
            assert_eq!(t.colors.accent, want);
            let mut same = t.colors;
            (same.accent, same.accent_hover, same.accent_pressed, same.on_accent, same.accent_soft) =
                (base.colors.accent, base.colors.accent_hover, base.colors.accent_pressed, base.colors.on_accent, base.colors.accent_soft);
            assert_eq!(same, base.colors, "accent {i} changed more than the accent family");
            // Glyphs on a filled accent control (WCAG large text / icons: 3:1), and the accent
            // itself as a toggle or ring on the window background.
            assert!(contrast(t.colors.on_accent, t.colors.accent) >= 3.0, "accent {i} dark={dark}: on_accent");
            assert!(contrast(t.colors.accent, t.colors.bg) >= 2.5, "accent {i} dark={dark}: on the background");
            // Hover and pressed differ from the accent, soft stays close to the surface.
            assert_ne!(t.colors.accent_hover, t.colors.accent);
            assert_ne!(t.colors.accent_pressed, t.colors.accent);
            assert!(contrast(t.colors.accent_soft, t.colors.surface) < 1.55, "accent {i} dark={dark}: soft");
        }
    }
}
