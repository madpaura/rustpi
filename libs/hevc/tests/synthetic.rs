//! What x265 never writes (so the ffmpeg comparison cannot reach it): RPS sets predicted from
//! other sets, long-term references from the SPS and the slice (with an MSB cycle), tiles with
//! explicit sizes, reference list modification, entry points, a slice header extension that
//! needs an emulation prevention byte. The streams are written bit by bit here; the expected
//! values are worked out from the specification's equations by hand.

use vibe_hevc::dpb::Dpb;
use vibe_hevc::nal::{Header, kind};
use vibe_hevc::pps::Pps;
use vibe_hevc::rps::ShortTermRps;
use vibe_hevc::slice::{LongTerm, SliceHeader, SliceType};
use vibe_hevc::sps::Sps;

#[derive(Default)]
struct W {
    bits: Vec<bool>,
}

impl W {
    fn u(&mut self, n: u32, v: u64) -> &mut Self {
        for i in (0..n).rev() {
            self.bits.push(v >> i & 1 == 1);
        }
        self
    }
    fn f(&mut self, b: bool) -> &mut Self {
        self.u(1, b as u64)
    }
    fn ue(&mut self, v: u32) -> &mut Self {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0).u(len, x)
    }
    fn se(&mut self, v: i32) -> &mut Self {
        let k = if v > 0 {
            2 * v as u32 - 1
        } else {
            (-2 * v) as u32
        };
        self.ue(k)
    }
    /// The RBSP bytes after `rbsp_trailing_bits()` (or after the slice header's
    /// `byte_alignment()` when `trailing` is false: the caller wrote it).
    fn bytes(&self, trailing: bool) -> Vec<u8> {
        let mut b = self.bits.clone();
        if trailing {
            b.push(true);
        }
        while !b.len().is_multiple_of(8) {
            b.push(false);
        }
        b.chunks(8)
            .map(|c| c.iter().fold(0u8, |a, &x| a << 1 | x as u8))
            .collect()
    }
}

/// NAL header + RBSP, with emulation prevention.
fn nal(kind: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![kind << 1, 1];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn sps() -> Vec<u8> {
    let mut w = W::default();
    w.u(4, 0).u(3, 0).f(true);
    // profile_tier_level: Main, compatible with 1 and 2, level 3.1.
    w.u(2, 0)
        .f(false)
        .u(5, 1)
        .u(32, 0x6000_0000)
        .u(4, 0b1001)
        .u(43, 0)
        .f(false)
        .u(8, 93);
    w.ue(0).ue(1).ue(128).ue(64).f(false); // id, 4:2:0, 128x64, no window
    w.ue(0).ue(0).ue(4); // 8 bits, 8 bits of POC LSB
    w.f(true).ue(5).ue(0).ue(0); // DPB 6, no reordering
    w.ue(0).ue(1).ue(0).ue(2).ue(0).ue(0); // CB 8..16, TB 4..16, depths 0
    w.f(false).f(false).f(false).f(false); // scaling, AMP, SAO, PCM
    w.ue(3);
    // Set 0: -1, -3, both used.
    w.ue(2).ue(0).ue(0).f(true).ue(1).f(true);
    // Set 1 from set 0, deltaRps -1: keep -1-1 = -2 (used), drop -3-1 (unused, no delta),
    // add -1 (used).
    w.f(true).f(true).ue(0).f(true).f(false).f(false).f(true);
    // Set 2 from set 1, deltaRps +2: -1+2 = +1 (used), -2+2 = 0 dropped, +2 (used).
    w.f(true).f(false).ue(1).f(true).f(false).f(false).f(true);
    // Long-term pictures in the SPS: LSB 10 used, LSB 20 not.
    w.f(true).ue(2).u(8, 10).f(true).u(8, 20).f(false);
    w.f(true).f(false).f(false).f(false); // temporal MVP, no smoothing, no VUI, no extension
    nal(kind::SPS, &w.bytes(true))
}

fn pps() -> Vec<u8> {
    let mut w = W::default();
    w.ue(0).ue(0).f(false).f(true).u(3, 2).f(false).f(true); // output flag, 2 extra bits, cabac init
    w.ue(1).ue(0).se(-4).f(false).f(false); // L0 2, L1 1, init QP 22
    w.f(true).ue(1).se(2).se(-3).f(true); // cu_qp_delta depth 1, cb +2, cr -3, slice offsets
    w.f(false).f(false).f(false); // no weights, no bypass
    // Tiles 3x2 of an 8x4-CTB picture: columns 2, 3, (3); rows 1, (3).
    w.f(true)
        .f(false)
        .ue(2)
        .ue(1)
        .f(false)
        .ue(1)
        .ue(2)
        .ue(0)
        .f(false);
    w.f(true); // loop filter across slices
    w.f(true).f(true).f(false).se(2).se(-1); // deblocking override, beta +2, tc -1
    w.f(false).f(true).ue(0).f(true).f(false); // list modification, header extension
    nal(kind::PPS, &w.bytes(true))
}

/// A P slice at POC LSB 30, and its header's RBSP length in bits before the slice data.
fn slice() -> (Vec<u8>, usize) {
    let mut w = W::default();
    w.f(true).ue(0).f(false).f(false); // first, PPS 0, 2 reserved bits
    w.ue(1).f(true).u(8, 30); // P, output, POC LSB 30
    w.f(true).u(2, 0); // SPS set 0
    // One long-term picture from the SPS (index 0) and one here: LSB 200, MSB cycle 1.
    w.ue(1)
        .ue(1)
        .u(1, 0)
        .f(false)
        .u(8, 200)
        .f(true)
        .f(true)
        .ue(1);
    w.f(true); // slice temporal MVP
    w.f(true).ue(3); // 4 active in L0
    w.f(true).u(2, 3).u(2, 2).u(2, 1).u(2, 0); // list_entry_l0 reversed
    w.f(true).ue(2).ue(2); // cabac_init, collocated_ref_idx 2, 3 merge candidates
    w.se(5).se(1).se(-1); // QP 27, cb +1, cr -1
    w.f(true).f(false).se(-2).se(3); // deblocking: on, beta -2, tc +3
    w.f(false); // not across slices
    w.ue(2).ue(9).u(10, 99).u(10, 499); // entry points 100 and 500
    w.ue(4).u(32, 0); // header extension: 4 zero bytes
    w.f(true);
    while !w.bits.len().is_multiple_of(8) {
        w.f(false);
    }
    let header_bytes = w.bits.len() / 8;
    let mut rbsp = w.bytes(false);
    rbsp.extend_from_slice(&[0xA5, 0x5A, 0xC3]);
    (nal(kind::TRAIL_R, &rbsp), header_bytes)
}

fn parsed() -> (Sps, Pps, SliceHeader, usize) {
    let s = Sps::parse(&sps(), None).unwrap();
    let mut spss = vec![None; 16];
    spss[0] = Some(s.clone());
    let p = Pps::parse(&pps(), &spss, None).unwrap();
    let mut ppss = vec![None; 64];
    ppss[0] = Some(p.clone());
    let (unit, header_bytes) = slice();
    let sh = SliceHeader::parse(&unit, &spss, &ppss, None, None).unwrap();
    // The escaped header: NAL header (2) + RBSP header bytes + the prevention byte(s).
    let escaped = nal(kind::TRAIL_R, &slice_rbsp_header(&unit, header_bytes)).len();
    (s, p, sh, escaped)
}

/// The header part of the slice's RBSP (unescaped from `unit`).
fn slice_rbsp_header(unit: &[u8], header_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut zeros = 0;
    for &b in &unit[2..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out.truncate(header_bytes);
    out
}

#[test]
fn sps_predicted_sets_and_long_term_pictures() {
    let (s, ..) = parsed();
    assert_eq!((s.width_in_ctbs(), s.height_in_ctbs()), (8, 4));
    assert_eq!(s.st_rps.len(), 3);
    let s0 = &s.st_rps[0];
    assert_eq!((s0.num_negative, s0.num_positive), (2, 0));
    assert_eq!(&s0.delta_poc_s0[..2], &[-1, -3]);
    let s1 = &s.st_rps[1];
    assert_eq!((s1.num_negative, s1.num_positive), (2, 0));
    assert_eq!(&s1.delta_poc_s0[..2], &[-1, -2]);
    assert_eq!(&s1.used_s0[..2], &[true, true]);
    let s2 = &s.st_rps[2];
    assert_eq!((s2.num_negative, s2.num_positive), (0, 2));
    assert_eq!(&s2.delta_poc_s1[..2], &[1, 2]);
    assert_eq!(&s2.used_s1[..2], &[true, true]);
    assert_eq!(s.lt_ref_pics, vec![(10, true), (20, false)]);
}

#[test]
fn pps_explicit_tiles_and_offsets() {
    let (_, p, ..) = parsed();
    assert_eq!(p.column_widths, vec![2, 3, 3]);
    assert_eq!(p.row_heights, vec![1, 3]);
    assert!(!p.loop_filter_across_tiles);
    assert_eq!(p.init_qp, 22);
    assert_eq!((p.cb_qp_offset, p.cr_qp_offset), (2, -3));
    assert_eq!((p.beta_offset_div2, p.tc_offset_div2), (2, -1));
    assert_eq!(
        (p.num_extra_slice_header_bits, p.diff_cu_qp_delta_depth),
        (2, 1)
    );
    assert!(p.lists_modification_present && p.slice_segment_header_extension_present);
}

#[test]
fn slice_header_long_term_lists_entry_points() {
    let (s, _, sh, escaped) = parsed();
    assert_eq!(sh.slice_type, SliceType::P);
    assert_eq!(sh.poc_lsb, 30);
    assert_eq!(sh.st_rps, s.st_rps[0]);
    assert_eq!(sh.st_rps_bits, 0);
    assert_eq!(
        sh.long_term,
        vec![
            LongTerm {
                poc_lsb: 10,
                used_by_curr_pic: true,
                msb_present: false,
                delta_poc_msb_cycle: 0
            },
            LongTerm {
                poc_lsb: 200,
                used_by_curr_pic: true,
                msb_present: true,
                delta_poc_msb_cycle: 1
            },
        ]
    );
    // ue(1) ue(1) u(1) f u(8) f f ue(1): 3+3+1+1+8+1+1+3 bits.
    assert_eq!(sh.lt_bits, 21);
    assert_eq!(sh.num_pic_total_curr(), 4);
    assert_eq!(sh.num_ref_idx_l0_active, 4);
    assert_eq!(&sh.list_entry_l0.unwrap()[..4], &[3, 2, 1, 0]);
    assert!(sh.cabac_init && sh.collocated_from_l0 && sh.temporal_mvp);
    assert_eq!(sh.collocated_ref_idx, 2);
    assert_eq!(sh.max_num_merge_cand, 3);
    assert_eq!((sh.qp_delta, sh.cb_qp_offset, sh.cr_qp_offset), (5, 1, -1));
    assert_eq!(
        (
            sh.deblocking_disabled,
            sh.beta_offset_div2,
            sh.tc_offset_div2
        ),
        (false, -2, 3)
    );
    assert!(!sh.loop_filter_across_slices);
    assert_eq!(sh.entry_point_offsets, vec![100, 500]);
    // The four zero bytes of the extension need a prevention byte: the data offset counts it.
    let (unit, header_bytes) = slice();
    assert!(
        escaped > header_bytes + 2,
        "the test stream must contain an emulation prevention byte"
    );
    assert_eq!(sh.data_offset, escaped);
    assert_eq!(&unit[sh.data_offset..], &[0xA5, 0x5A, 0xC3]);
}

#[test]
fn dpb_resolves_short_and_long_term_references() {
    let (s, _, sh, _) = parsed();
    // Earlier pictures: an IDR at POC -56, then 10, 27, 29, each keeping all before it as
    // (unused) short-term references. The slice at POC 30 then names 29 and 27 short-term,
    // 10 by its LSB and -56 by LSB 200 with one MSB cycle (8-5: 30 - 256 - 30 + 200).
    let mut dpb = Dpb::new(7);
    let mut prior = |poc: i32, earlier: &[i32], idr: bool| {
        let mut p = sh.clone();
        p.nal = Header {
            kind: if idr { kind::IDR_W_RADL } else { kind::TRAIL_R },
            layer_id: 0,
            temporal_id: 0,
        };
        p.slice_type = SliceType::I;
        p.long_term.clear();
        let mut rps = ShortTermRps::default();
        for (i, &e) in earlier.iter().enumerate() {
            rps.delta_poc_s0[i] = e - poc;
        }
        rps.num_negative = earlier.len() as u8;
        p.st_rps = rps;
        let pic = dpb.begin(&p, &s, poc, idr).unwrap();
        dpb.end(&s);
        pic
    };
    prior(-56, &[], true);
    prior(10, &[-56], false);
    prior(27, &[10, -56], false);
    prior(29, &[27, 10, -56], false);
    let pic = dpb.begin(&sh, &s, 30, false).unwrap();
    let pocs: Vec<(i32, bool)> = pic
        .list0
        .iter()
        .map(|&i| (pic.refs[i as usize].poc, pic.refs[i as usize].long_term))
        .collect();
    // Initial list: 29, 27 (short-term, closest first), 10, -56 (long-term); reversed by the
    // modification.
    assert_eq!(
        pocs,
        vec![(-56, true), (10, true), (27, false), (29, false)]
    );
    assert!(pic.list1.is_empty());
}

/// Damaged parameter sets and headers are errors, never panics (overflow checks included:
/// run in the dev profile), and whatever parses can be given to the POC and DPB logic.
#[test]
fn damaged_headers_never_panic() {
    use vibe_hevc::poc::PocState;
    let good = [sps(), pps(), slice().0];
    let mut seed = 0x1234_5678u64;
    let mut rnd = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut parsed_slices = 0;
    for _ in 0..30_000 {
        let mut units = good.clone();
        let which = rnd(3);
        let u = &mut units[which];
        for _ in 0..1 + rnd(4) {
            let i = 2 + rnd(u.len() - 2);
            u[i] ^= 1 << rnd(8);
        }
        if rnd(8) == 0 {
            let cut = 2 + rnd(u.len() - 2);
            u.truncate(cut);
        }
        let Ok(s) = Sps::parse(&units[0], None) else {
            continue;
        };
        let mut spss = vec![None; 16];
        let sid = s.id as usize;
        spss[sid] = Some(s);
        let Ok(p) = Pps::parse(&units[1], &spss, None) else {
            continue;
        };
        let mut ppss = vec![None; 64];
        let pid = p.id as usize;
        ppss[pid] = Some(p);
        let Ok(sh) = SliceHeader::parse(&units[2], &spss, &ppss, None, None) else {
            continue;
        };
        parsed_slices += 1;
        let sps = spss[ppss[sh.pps_id as usize].as_ref().unwrap().sps_id as usize]
            .as_ref()
            .unwrap();
        let mut poc = PocState::default();
        let pc = poc.picture(&sh, sps.log2_max_poc_lsb);
        let mut dpb = Dpb::new(17);
        let _ = dpb.begin(&sh, sps, pc, false);
        dpb.end(sps);
        dpb.flush();
    }
    assert!(
        parsed_slices > 1000,
        "too few damaged streams parsed ({parsed_slices}) to mean anything"
    );
}

#[test]
fn huge_msb_cycle_is_refused_or_harmless() {
    // The slice of `slice()` with delta_poc_msb_cycle_lt = 2^24 (limit 2^24 for 8 LSB bits) and
    // just above it.
    for (cycle, ok) in [(1u32 << 24, true), ((1 << 24) + 1, false)] {
        let mut w = W::default();
        w.f(true)
            .ue(0)
            .f(false)
            .f(false)
            .ue(1)
            .f(true)
            .u(8, 30)
            .f(true)
            .u(2, 0);
        w.ue(1)
            .ue(1)
            .u(1, 0)
            .f(false)
            .u(8, 200)
            .f(true)
            .f(true)
            .ue(cycle);
        w.f(true)
            .f(true)
            .ue(3)
            .f(false)
            .f(true)
            .ue(2)
            .ue(2)
            .se(5)
            .se(1)
            .se(-1);
        w.f(false).f(false).ue(0).ue(0).f(true);
        while !w.bits.len().is_multiple_of(8) {
            w.f(false);
        }
        let mut rbsp = w.bytes(false);
        rbsp.push(0xA5);
        let unit = nal(kind::TRAIL_R, &rbsp);
        let (s, p, ..) = parsed();
        let mut spss = vec![None; 16];
        spss[0] = Some(s.clone());
        let mut ppss = vec![None; 64];
        ppss[0] = Some(p);
        let r = SliceHeader::parse(&unit, &spss, &ppss, None, None);
        assert_eq!(r.is_ok(), ok, "cycle {cycle}: {r:?}");
        if let Ok(sh) = r {
            let mut dpb = Dpb::new(7);
            assert!(dpb.begin(&sh, &s, 30, false).is_err(), "no such picture");
        }
    }
}
