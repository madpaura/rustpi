//! Video pictures (planar YUV 4:2:0, "I420") drawn into a canvas: converted to opaque
//! `0xFFRRGGBB` (ITU-R BT.601, limited range: what H.264 streams without colour information
//! mean) and scaled to a rectangle (nearest neighbour; a 1:1 copy of rows when sizes match).

use alloc::vec::Vec;

use crate::{Canvas, Rect};

/// A picture's three planes.
#[derive(Clone, Copy, Debug)]
pub struct I420<'a> {
    /// Luma plane.
    pub y: &'a [u8],
    /// Chroma planes (half size both ways).
    pub u: &'a [u8],
    /// See `u`.
    pub v: &'a [u8],
    /// Bytes per luma row.
    pub y_stride: usize,
    /// Bytes per chroma row.
    pub c_stride: usize,
    /// Visible width.
    pub width: u32,
    /// Visible height.
    pub height: u32,
}

impl<'a> I420<'a> {
    /// The planes of one buffer laid out as decoders write them: luma (`stride x rows`), then
    /// each chroma plane at half both ways. `None` if the buffer is too short for the visible
    /// size.
    pub fn from_buffer(
        buf: &'a [u8],
        width: u32,
        height: u32,
        stride: u32,
        rows: u32,
    ) -> Option<Self> {
        let (s, r) = (stride as usize, rows as usize);
        let cs = s / 2;
        let ysz = s.checked_mul(r)?;
        let csz = cs.checked_mul(r / 2)?;
        if width > stride || height > rows || buf.len() < ysz + 2 * csz {
            return None;
        }
        Some(I420 {
            y: &buf[..ysz],
            u: &buf[ysz..ysz + csz],
            v: &buf[ysz + csz..ysz + 2 * csz],
            y_stride: s,
            c_stride: cs,
            width,
            height,
        })
    }

    /// The largest rectangle of the picture's aspect ratio centred in `area` (letterboxed).
    pub fn fit(&self, area: Rect) -> Rect {
        let (w, h) = (self.width.max(1) as i64, self.height.max(1) as i64);
        let (aw, ah) = (area.w.max(0) as i64, area.h.max(0) as i64);
        let (fw, fh) = if aw * h <= ah * w {
            (aw, aw * h / w)
        } else {
            (ah * w / h, ah)
        };
        Rect::new(
            area.x + ((aw - fw) / 2) as i32,
            area.y + ((ah - fh) / 2) as i32,
            fw as i32,
            fh as i32,
        )
    }
}

#[inline(always)]
fn pixel(y: u8, u: i32, v: i32) -> u32 {
    let c = 298 * (y as i32 - 16);
    let r = ((c + 409 * v + 128) >> 8).clamp(0, 255) as u32;
    let g = ((c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u32;
    let b = ((c + 516 * u + 128) >> 8).clamp(0, 255) as u32;
    0xff00_0000 | r << 16 | g << 8 | b
}

/// Draws `pic` scaled into local rectangle `dst` of `canvas` (only the clipped part is
/// touched).
pub fn draw_i420(canvas: &mut Canvas<'_>, dst: Rect, pic: &I420<'_>) {
    if dst.is_empty() || pic.width == 0 || pic.height == 0 {
        return;
    }
    let (sw, sh) = (pic.width as i64, pic.height as i64);
    let (dw, dh) = (dst.w as i64, dst.h as i64);
    // Source column of each destination column (from the destination's left edge).
    let map: Vec<u32> = if dw == sw {
        Vec::new()
    } else {
        (0..dw).map(|x| ((x * sw) / dw) as u32).collect()
    };
    canvas.for_each_row(dst, |ly, lx, row| {
        let sy = (((ly - dst.y) as i64 * sh) / dh) as usize;
        let yrow = &pic.y[sy * pic.y_stride..];
        let crow = (sy / 2) * pic.c_stride;
        let (urow, vrow) = (&pic.u[crow..], &pic.v[crow..]);
        let x0 = (lx - dst.x) as usize;
        if map.is_empty() {
            for (i, out) in row.iter_mut().enumerate() {
                let sx = x0 + i;
                let u = urow[sx / 2] as i32 - 128;
                let v = vrow[sx / 2] as i32 - 128;
                *out = pixel(yrow[sx], u, v);
            }
        } else {
            for (i, out) in row.iter_mut().enumerate() {
                let sx = map[x0 + i] as usize;
                let u = urow[sx / 2] as i32 - 128;
                let v = vrow[sx / 2] as i32 - 128;
                *out = pixel(yrow[sx], u, v);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Surface;

    /// A 4x4 picture: luma ramps, chroma per 2x2 block.
    fn pic(buf: &mut Vec<u8>) -> I420<'_> {
        buf.clear();
        buf.extend((0..16).map(|i| 16 + i * 14));
        buf.extend([128, 255, 0, 128]); // U
        buf.extend([128, 0, 255, 128]); // V
        I420::from_buffer(buf, 4, 4, 4, 4).unwrap()
    }

    #[test]
    fn colours_and_scaling() {
        let mut b = Vec::new();
        let p = pic(&mut b);
        // Black and white points of limited range, neutral chroma.
        assert_eq!(pixel(16, 0, 0), 0xff00_0000);
        assert_eq!(pixel(235, 0, 0), 0xffff_ffff);
        // Pure blue-ish: high U.
        assert_eq!(pixel(41, 112, -18) & 0xff, 0xff);
        let mut s = Surface::new(8, 8);
        {
            let mut c = s.canvas();
            draw_i420(&mut c, Rect::new(0, 0, 4, 4), &p);
            // Scaled 2x into the right half, clipped by the canvas at the bottom.
            draw_i420(&mut c, Rect::new(4, 2, 8, 8), &p);
        }
        // 1:1: pixel (0,0) is luma 16 with neutral chroma: black.
        assert_eq!(s.pixel(0, 0), Some(0xff00_0000));
        // The 2x copy repeats each source pixel twice.
        assert_eq!(s.pixel(4, 2), s.pixel(5, 3));
        assert_eq!(s.pixel(4, 2), s.pixel(0, 0));
        // Outside both rectangles: untouched.
        assert_eq!(s.pixel(0, 7), Some(0));
        // Fit: a 16:9 picture in a square is letterboxed top and bottom.
        let wide = I420 {
            width: 1920,
            height: 1080,
            ..p
        };
        assert_eq!(
            wide.fit(Rect::new(0, 0, 640, 640)),
            Rect::new(0, 140, 640, 360)
        );
        // Too short a buffer: refused.
        assert!(I420::from_buffer(&[0u8; 10], 4, 4, 4, 4).is_none());
    }
}
