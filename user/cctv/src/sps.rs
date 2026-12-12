//! The picture size in an H.264 sequence parameter set (ITU-T H.264 7.3.2.1.1): what the
//! decoder is set up for before the first picture, and whether the Pi's decoder can take it.

/// What an SPS says about the pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub profile: u8,
    pub level: u8,
    /// Coded size (whole macroblocks).
    pub coded_width: u32,
    pub coded_height: u32,
    /// Visible size (after cropping).
    pub width: u32,
    pub height: u32,
}

struct Bits<'a> {
    data: &'a [u8],
    /// Zero bytes just read (emulation prevention: `00 00 03` drops the 03).
    zeros: u32,
    byte: usize,
    cur: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, zeros: 0, byte: 0, cur: 0, left: 0 }
    }

    /// The next payload byte (skipping `00 00 03`'s 03).
    fn next_byte(&mut self) -> Option<u8> {
        loop {
            let b = *self.data.get(self.byte)?;
            self.byte += 1;
            if self.zeros >= 2 && b == 3 {
                self.zeros = 0;
                continue;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            return Some(b);
        }
    }

    fn bit(&mut self) -> Option<u32> {
        if self.left == 0 {
            self.cur = self.next_byte()?;
            self.left = 8;
        }
        self.left -= 1;
        Some(((self.cur >> self.left) & 1) as u32)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64).min(u32::MAX as u64) as u32)
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k & 1 == 1 { ((k + 1) / 2) as i32 } else { (-(k / 2)) as i32 })
    }
}

fn skip_scaling_list(b: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + b.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Reads an SPS NAL unit (with its one-byte header, without a start code).
pub fn parse(nal: &[u8]) -> Option<Info> {
    if nal.first()? & 31 != 7 {
        return None;
    }
    let mut b = Bits::new(&nal[1..]);
    let profile = b.bits(8)? as u8;
    b.bits(8)?; // constraint flags
    let level = b.bits(8)? as u8;
    b.ue()?; // seq_parameter_set_id
    let mut chroma = 1;
    let mut separate = false;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = b.ue()?;
        if chroma == 3 {
            separate = b.bit()? == 1;
        }
        b.ue()?; // bit_depth_luma_minus8
        b.ue()?; // bit_depth_chroma_minus8
        b.bit()?; // qpprime_y_zero_transform_bypass
        if b.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if b.bit()? == 1 {
                    skip_scaling_list(&mut b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.bit()?;
            b.se()?;
            b.se()?;
            let n = b.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.bit()?; // gaps_in_frame_num_value_allowed
    let w_mbs = b.ue()?.checked_add(1)?;
    let h_units = b.ue()?.checked_add(1)?;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 {
        b.bit()?; // mb_adaptive_frame_field
    }
    b.bit()?; // direct_8x8_inference
    let coded_width = w_mbs.checked_mul(16)?;
    let coded_height = h_units.checked_mul(16)?.checked_mul(2 - frame_mbs_only)?;
    let (mut width, mut height) = (coded_width, coded_height);
    if b.bit()? == 1 {
        let (l, r, t, btm) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
        let (sub_w, sub_h) = match (chroma, separate) {
            (0, _) | (3, true) => (1, 1),
            (1, _) => (2, 2),
            (2, _) => (2, 1),
            _ => (1, 1),
        };
        let cx = sub_w;
        let cy = sub_h * (2 - frame_mbs_only);
        width = width.checked_sub(l.checked_add(r)?.checked_mul(cx)?)?;
        height = height.checked_sub(t.checked_add(btm)?.checked_mul(cy)?)?;
    }
    Some(Info { profile, level, coded_width, coded_height, width, height })
}
