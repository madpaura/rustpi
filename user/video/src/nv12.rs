//! NV12 (a luma plane, then one plane of interleaved Cb, Cr pairs at half resolution) into the
//! I420 layout `vibe_gfx::yuv::I420::from_buffer` reads (luma `pitch x rows`, then Cb and Cr
//! planes of `pitch / 2 x rows / 2`): what the window draws when the display has no video
//! plane. One pass, no allocation once `out` has grown.

/// The layout of an NV12 picture in its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12 {
    pub pitch: u32,
    /// Luma rows in the buffer (the coded height rounded up).
    pub rows: u32,
    pub chroma_offset: u32,
    pub chroma_rows: u32,
}

impl Nv12 {
    /// Bytes the source must hold.
    pub fn source_len(&self) -> usize {
        self.chroma_offset as usize + self.pitch as usize * self.chroma_rows as usize
    }

    /// Bytes of the I420 result.
    pub fn i420_len(&self) -> usize {
        let (p, r) = (self.pitch as usize, self.rows as usize);
        p * r + 2 * (p / 2) * (r / 2)
    }
}

/// Converts `src` laid out as `l` into `out` (resized), I420 with stride `l.pitch` and `l.rows`
/// rows. `false` (nothing written) when `src` is too short or the layout odd.
pub fn to_i420(src: &[u8], l: &Nv12, out: &mut alloc::vec::Vec<u8>) -> bool {
    let (p, r) = (l.pitch as usize, l.rows as usize);
    if p == 0
        || p % 2 != 0
        || r % 2 != 0
        || src.len() < l.source_len()
        || l.chroma_rows as usize * 2 < r
    {
        return false;
    }
    out.resize(l.i420_len(), 0);
    let (y, c) = out.split_at_mut(p * r);
    y.copy_from_slice(&src[..p * r]);
    let (cp, cr) = (p / 2, r / 2);
    let (u, v) = c.split_at_mut(cp * cr);
    let base = l.chroma_offset as usize;
    for row in 0..cr {
        let s = &src[base + row * p..base + row * p + p];
        let (ur, vr) = (&mut u[row * cp..][..cp], &mut v[row * cp..][..cp]);
        for (k, pair) in s.as_chunks::<2>().0.iter().enumerate() {
            ur[k] = pair[0];
            vr[k] = pair[1];
        }
    }
    true
}
