use alloc::vec;
use alloc::vec::Vec;

use crate::check::{profile_supported, refusal};
use crate::nv12::{Nv12, to_i420};
use crate::stats::{Playback, cpu_percent};

#[test]
fn what_the_board_plays() {
    assert!(refusal(100, "High", 1280, 720).is_none());
    assert!(refusal(100, "High", 1920, 1080).is_none());
    assert!(refusal(66, "Baseline", 320, 180).is_none());
    assert!(refusal(77, "Main", 1920, 1088).is_none());
    assert!(
        refusal(100, "High", 2560, 1440)
            .unwrap()
            .contains("up to 1920x1080")
    );
    assert!(refusal(100, "High", 1920, 1200).is_some());
    assert!(
        refusal(100, "High", 256, 144)
            .unwrap()
            .contains("256 pixels wide or less")
    );
    assert!(refusal(100, "High", 176, 144).is_some());
    assert!(refusal(100, "High", 258, 144).is_none());
    assert!(
        refusal(110, "High 10", 1280, 720)
            .unwrap()
            .contains("High 10")
    );
    for p in [88, 110, 122, 244, 118, 128, 0] {
        assert!(!profile_supported(p), "{p}");
    }
}

#[test]
fn nv12_to_i420() {
    // 4x2 visible in a pitch of 6 with 4 rows (2 of padding), chroma after 4 rows.
    let l = Nv12 {
        pitch: 6,
        rows: 4,
        chroma_offset: 24,
        chroma_rows: 2,
    };
    let mut src: Vec<u8> = (0..24).collect();
    src.extend_from_slice(&[100, 200, 101, 201, 102, 202, 103, 203, 104, 204, 105, 205]);
    let mut out = Vec::new();
    assert!(to_i420(&src, &l, &mut out));
    assert_eq!(out.len(), 24 + 6 + 6);
    assert_eq!(&out[..24], &src[..24]);
    assert_eq!(&out[24..30], &[100, 101, 102, 103, 104, 105]);
    assert_eq!(&out[30..], &[200, 201, 202, 203, 204, 205]);
    // The window's reader takes it.
    let pic = vibe_gfx_check(&out, 4, 2, 6, 4);
    assert!(pic);
    // Too short or odd: refused, nothing written.
    let mut o2 = vec![7u8; 3];
    assert!(!to_i420(&src[..30], &l, &mut o2));
    assert_eq!(o2, [7, 7, 7]);
    let odd = Nv12 { pitch: 5, ..l };
    assert!(!to_i420(&src, &odd, &mut o2));
}

/// What `I420::from_buffer` requires of the result (sizes), without depending on vibe-gfx here.
fn vibe_gfx_check(buf: &[u8], width: u32, height: u32, stride: u32, rows: u32) -> bool {
    let (s, r) = (stride as usize, rows as usize);
    width <= stride && height <= rows && buf.len() >= s * r + 2 * (s / 2) * (r / 2)
}

#[test]
fn playback_statistics() {
    let mut p = Playback::new(33_333);
    // 30 pictures a second, exactly on time, one 20 ms late, one dropped.
    for i in 0..31u64 {
        let late = if i == 10 { 20_000 } else { 0 };
        p.shown(late, 1_000_000 + i * 33_333);
    }
    p.dropped();
    assert_eq!((p.shown, p.late, p.dropped), (31, 1, 1));
    assert_eq!(p.worst_late_us, 20_000);
    let r = p.rate_milli();
    assert!((29_990..=30_010).contains(&r), "{r}");
    assert_eq!(p.nominal_milli(), 30_000);
    assert_eq!(p.longest_gap_us, 33_333);
    assert!(p.summary().contains("31 shown, 1 dropped, 1 late"));
    assert_eq!(Playback::new(33_333).rate_milli(), 0);
    // CPU: 4 CPUs idle 3.5 of 4 seconds-worth over 1 s -> 13 % (rounded up).
    assert_eq!(cpu_percent(3_500_000_000, 1_000_000_000, 4), 13);
    assert_eq!(cpu_percent(5_000_000_000, 1_000_000_000, 4), 0);
    assert_eq!(cpu_percent(0, 1_000_000_000, 4), 100);
}
