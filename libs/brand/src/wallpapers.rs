//! The desktop's wallpapers, shared by the compositor (which shows them) and the Settings app
//! (which shows their thumbnails): the built-in ones, drawn at any size, and pictures (PNG files
//! in [`vibe_proto::WALLPAPER_DIR`]), scaled to cover the screen. Names and their rules are
//! `vibe_proto`'s ([`vibe_proto::wallpaper_ok`]).

use alloc::string::String;

use vibe_gfx::resample::Resampler;
use vibe_gfx::{Rasterizer, Size, Surface};

use crate::Fonts;

/// The built-in wallpapers' titles, by [`vibe_proto::BUILTIN_WALLPAPERS`] id.
pub fn builtin_title(id: &str) -> Option<&'static str> {
    match id {
        "lagoon" => Some("Lagoon"),
        "rustpi" => Some("RustPi"),
        "ember" => Some("Ember"),
        "banana" => Some("RustPi Banana"),
        _ => None,
    }
}

/// Whether built-in wallpaper `id` has a light and a dark version (Lagoon, Ember); the RustPi
/// ones are the same in both themes.
pub fn follows_theme(id: &str) -> bool {
    crate::Identity::of_wallpaper(id).is_none()
}

/// What to call a wallpaper: a built-in one's title, a picture's file name without `.png`.
pub fn title(name: &str) -> String {
    if let Some(t) = builtin_title(name) {
        return String::from(t);
    }
    let file = vibe_proto::wallpaper_picture(name).unwrap_or(name);
    String::from(&file[..file.len().saturating_sub(4)])
}

/// Draws the built-in wallpaper `id` (Lagoon for an unknown id) at `size`; Lagoon and Ember have
/// a light and a dark version, RustPi and RustPi Banana one for both.
pub fn render_builtin(id: &str, size: Size, dark: bool, fonts: &mut Fonts<'_, '_>) -> Surface<'static> {
    if let Some(identity) = crate::Identity::of_wallpaper(id) {
        let mut s = Surface::new(size.w, size.h);
        crate::draw_wallpaper_of(identity, &mut s.canvas(), &mut Rasterizer::new(), fonts);
        return s;
    }
    if id == "ember" {
        return crate::ember::render(size, dark);
    }
    crate::lagoon::render(size, dark)
}

/// The most pixels a wallpaper picture may have (a 16-bit 6016 × 3384 photo fits).
pub const MAX_PICTURE_PIXELS: u64 = 40 << 20;

/// A PNG picture scaled to cover `size`, made opaque (transparent parts show black). The
/// picture is never held at its own size: its rows go to the scaler as they are decoded.
pub fn picture(png: &[u8], size: Size) -> Result<Surface<'static>, vibe_png::Error> {
    let info = vibe_png::read_info(png)?;
    let limits = vibe_png::Limits { max_pixels: MAX_PICTURE_PIXELS };
    let mut r = Resampler::cover(Size::new(info.width.min(16384) as i32, info.height.min(16384) as i32), size);
    vibe_png::decode_rows(png, limits, |_, row| r.push_row(row))?;
    let mut s = r.finish();
    for p in s.pixels_mut() {
        // Premultiplied over black: the colour stays, alpha becomes full.
        *p |= 0xff00_0000;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_has_a_title() {
        for id in vibe_proto::BUILTIN_WALLPAPERS {
            assert!(builtin_title(id).is_some(), "{id}");
        }
        assert_eq!(title("/data/wallpapers/Beach at dusk.png"), "Beach at dusk");
        assert_eq!(title("lagoon"), "Lagoon");
    }

    /// A 2 × 2 RGBA PNG: red, green / blue, transparent (written with vibe-flate).
    fn tiny_png() -> alloc::vec::Vec<u8> {
        use alloc::vec::Vec;
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0, 255, 0, 0, 255, 0, 255, 0, 255]);
        raw.extend_from_slice(&[0, 0, 0, 255, 255, 0, 0, 0, 0]);
        let z = vibe_flate::zlib::compress(&raw, vibe_flate::Level::new(6).unwrap());
        let mut f = vibe_png::SIGNATURE.to_vec();
        let mut chunk = |ty: &[u8; 4], body: &[u8]| {
            f.extend_from_slice(&(body.len() as u32).to_be_bytes());
            let at = f.len();
            f.extend_from_slice(ty);
            f.extend_from_slice(body);
            let crc = vibe_flate::crc32::crc32(&f[at..]);
            f.extend_from_slice(&crc.to_be_bytes());
        };
        chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0]);
        chunk(b"IDAT", &z);
        chunk(b"IEND", &[]);
        f
    }

    #[test]
    fn a_picture_covers_the_screen_opaque() {
        let s = picture(&tiny_png(), Size::new(40, 20)).unwrap();
        assert_eq!(s.size(), Size::new(40, 20));
        assert!(s.pixels().iter().all(|p| p >> 24 == 0xff));
        // 2 × 2 onto 40 × 20 crops half the rows: the top-left is red, the bottom-right black
        // (each with a little of its vertical neighbour: bilinear).
        let ch = |p: u32| [(p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff];
        let tl = ch(s.pixel(0, 0).unwrap());
        assert!(tl[0] > 240 && tl[1] < 16 && tl[2] < 16, "{tl:?}");
        let br = ch(s.pixel(39, 19).unwrap());
        assert!(br.iter().all(|&c| c < 16), "{br:?}");
        assert!(picture(b"not a png", Size::new(4, 4)).is_err());
    }
}
