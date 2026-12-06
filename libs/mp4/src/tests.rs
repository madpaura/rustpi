//! Movies built box by box.

use alloc::vec;
use alloc::vec::Vec;

use crate::*;

fn b(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![version, 0, 0, 0];
    v.extend_from_slice(body);
    b(kind, &v)
}

fn be32(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f, 0xac];
const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];

fn avcc() -> Vec<u8> {
    let mut v = vec![1, 100, 0, 31, 0xff, 0xe1];
    v.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
    v.extend_from_slice(SPS);
    v.push(1);
    v.extend_from_slice(&(PPS.len() as u16).to_be_bytes());
    v.extend_from_slice(PPS);
    b(b"avcC", &v)
}

fn avc1(w: u16, h: u16) -> Vec<u8> {
    let mut v = vec![0u8; 24];
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&[0u8; 50]);
    v.extend_from_slice(&avcc());
    b(b"avc1", &v)
}

/// A video track of 6 frames (I P B B P B in decode order would need ctts; here: 30 fps at
/// timescale 30000, delta 1000, composition offsets for one B frame), in two chunks of 4 + 2.
fn video_trak(co64: bool, elst_media_time: Option<i32>) -> Vec<u8> {
    let mut tkhd = vec![0u8; 8];
    tkhd.extend_from_slice(&be32(&[7, 0, 6000]));
    tkhd.extend_from_slice(&[0u8; 8 + 8 + 36]);
    tkhd.extend_from_slice(&be32(&[640 << 16, 360 << 16]));
    let mdhd = be32(&[0, 0, 30000, 6000, 0]);
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 13]);
    let mut stsd = be32(&[1]);
    stsd.extend_from_slice(&avc1(640, 360));
    let stts = be32(&[1, 6, 1000]);
    // Frame 2 is shown one frame later, frame 3 one earlier (a B frame).
    let ctts = be32(&[5, 2, 1000, 1, 2000, 1, 0, 1, 1000, 1, 1000]);
    let stsc = be32(&[2, 1, 4, 1, 2, 2, 1]);
    let stsz = be32(&[0, 6, 10, 20, 30, 40, 50, 60]);
    let chunks = if co64 {
        let mut v = be32(&[2]);
        v.extend_from_slice(&0x1_0000_0000u64.to_be_bytes());
        v.extend_from_slice(&0x1_0000_1000u64.to_be_bytes());
        full(b"co64", 0, &v)
    } else {
        full(b"stco", 0, &be32(&[2, 1000, 5000]))
    };
    let stss = be32(&[2, 1, 5]);
    let stbl = cat(&[
        full(b"stsd", 0, &stsd),
        full(b"stts", 0, &stts),
        full(b"ctts", 0, &ctts),
        full(b"stsc", 0, &stsc),
        full(b"stsz", 0, &stsz),
        chunks,
        full(b"stss", 0, &stss),
    ]);
    let minf = b(b"minf", &b(b"stbl", &stbl));
    let mdia = b(
        b"mdia",
        &cat(&[full(b"mdhd", 0, &mdhd), full(b"hdlr", 0, &hdlr), minf]),
    );
    let mut parts = vec![full(b"tkhd", 0, &tkhd)];
    if let Some(mt) = elst_media_time {
        let elst = be32(&[1, 200, mt as u32, 1 << 16]);
        parts.push(b(b"edts", &full(b"elst", 0, &elst)));
    }
    parts.push(mdia);
    b(b"trak", &cat(&parts))
}

fn movie(traks: &[Vec<u8>]) -> Vec<u8> {
    let mvhd = be32(&[0, 0, 1000, 200]);
    let mut body = full(b"mvhd", 0, &[mvhd, vec![0u8; 80]].concat());
    for t in traks {
        body.extend_from_slice(t);
    }
    b(b"moov", &body)
}

#[test]
fn video_track_tables() {
    let file = cat(&[
        b(b"ftyp", b"isom\0\0\0\0isom"),
        movie(&[video_trak(false, Some(1000))]),
        b(b"mdat", &[0u8; 16]),
    ]);
    let m = open(&mut &file[..], &Limits::default()).unwrap();
    assert_eq!(
        (m.timescale, m.duration, m.duration_us()),
        (1000, 200, 200_000)
    );
    let t = m.video().unwrap();
    assert_eq!((t.id, t.width, t.height, t.timescale), (7, 640, 360, 30000));
    let Codec::Avc(c) = &t.codec else { panic!() };
    assert_eq!((c.profile, c.level, c.nal_length_size), (100, 31, 4));
    assert_eq!((c.width, c.height), (640, 360));
    assert_eq!((c.sps[0].as_slice(), c.pps[0].as_slice()), (SPS, PPS));
    let offs: Vec<u64> = t.samples.iter().map(|s| s.offset).collect();
    assert_eq!(offs, [1000, 1010, 1030, 1060, 5000, 5050]);
    let sizes: Vec<u32> = t.samples.iter().map(|s| s.size).collect();
    assert_eq!(sizes, [10, 20, 30, 40, 50, 60]);
    let dts: Vec<u64> = t.samples.iter().map(|s| s.dts).collect();
    assert_eq!(dts, [0, 1000, 2000, 3000, 4000, 5000]);
    // pts = dts + ctts - elst media time (1000).
    let pts: Vec<i64> = t.samples.iter().map(|s| s.pts).collect();
    assert_eq!(pts, [0, 1000, 3000, 2000, 4000, 5000]);
    let sync: Vec<bool> = t.samples.iter().map(|s| s.sync).collect();
    assert_eq!(sync, [true, false, false, false, true, false]);
    // Seeking: the key frame at or before the time.
    assert_eq!(t.seek_index(0), Some(0));
    assert_eq!(t.seek_index(120_000), Some(0));
    assert_eq!(t.seek_index(140_000), Some(4));
    assert_eq!(t.seek_index(-5), Some(0));
    // Annex B: parameter sets, then a sample's NAL units with start codes.
    let mut out = Vec::new();
    c.annexb_header(&mut out);
    assert_eq!(out.len(), 4 + SPS.len() + 4 + PPS.len());
    out.clear();
    c.to_annexb(&[0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 1, 0x06], &mut out)
        .unwrap();
    assert_eq!(out, [0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x06]);
    assert!(c.to_annexb(&[0, 0, 0, 9, 0x65], &mut out).is_err());
}

#[test]
fn moov_at_the_end_and_64_bit_offsets() {
    let file = cat(&[
        b(b"ftyp", b"isom\0\0\0\0"),
        b(b"mdat", &[0u8; 64]),
        movie(&[video_trak(true, None)]),
    ]);
    let m = open(&mut &file[..], &Limits::default()).unwrap();
    let t = &m.tracks[0];
    assert_eq!(t.samples[0].offset, 0x1_0000_0000);
    assert_eq!(t.samples[5].offset, 0x1_0000_1000 + 50);
    // No edit list: presentation times are the composition times.
    assert_eq!(t.samples[0].pts, 1000);
}

#[test]
fn aac_configs() {
    // AAC-LC, 44.1 kHz, stereo: 00010 0100 0010 000.
    let lc = AacConfig::from_asc(&[0x12, 0x10]).unwrap();
    assert_eq!((lc.object_type, lc.sample_rate, lc.channels), (2, 44100, 2));
    // HE-AAC (SBR): 00101 0110 (24 kHz core) 0010 0011 (48 kHz) 00010 (LC core).
    let he = AacConfig::from_asc(&[0x2b, 0x11, 0x88, 0x00]).unwrap();
    assert_eq!(
        (
            he.object_type,
            he.core_object_type,
            he.core_sample_rate,
            he.sample_rate
        ),
        (5, 2, 24000, 48000)
    );
    // In an esds: ES descriptor, decoder config (MPEG-4 audio), decoder specific info.
    let mut dsi = vec![0x05, 2, 0x12, 0x10];
    let mut dc = vec![0x04, (13 + dsi.len()) as u8, 0x40, 0x15];
    dc.extend_from_slice(&[0u8; 11]);
    dc.append(&mut dsi);
    let mut es = vec![0x03, (3 + dc.len()) as u8, 0, 1, 0];
    es.extend_from_slice(&dc);
    let mut esds = vec![0u8; 4];
    esds.extend_from_slice(&es);
    let c = AacConfig::from_esds(&esds).unwrap().unwrap();
    assert_eq!(
        (c.sample_rate, c.channels, c.asc.as_slice()),
        (44100, 2, &[0x12u8, 0x10][..])
    );
    // MP3 (object 0x6b): not AAC.
    let mut mp3 = esds.clone();
    mp3[4 + 2 + 3 + 2] = 0x6b;
    assert_eq!(AacConfig::from_esds(&mp3), Ok(None));
}

use crate::aac::AacConfig;

#[test]
fn damaged_files_are_errors() {
    let good = cat(&[b(b"ftyp", b"isom"), movie(&[video_trak(false, None)])]);
    assert!(open(&mut &good[..], &Limits::default()).is_ok());
    // Every truncation: an error, never a panic.
    for n in 0..good.len() {
        let _ = open(&mut &good[..n], &Limits::default());
    }
    // Every single-byte corruption of the movie box: no panic.
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0xa5;
        let _ = open(&mut &bad[..], &Limits::default());
    }
    // A sample count far beyond the limit is refused before anything is allocated.
    let small = Limits {
        max_samples: 3,
        ..Limits::default()
    };
    assert_eq!(
        open(&mut &good[..], &small),
        Err(Error::TooLarge("samples"))
    );
    // Fragmented files and files without a movie.
    let frag = cat(&[b(b"ftyp", b"isom"), b(b"moof", &[])]);
    assert_eq!(
        open(&mut &frag[..], &Limits::default()),
        Err(Error::Fragmented)
    );
    let none = b(b"ftyp", b"isom");
    assert_eq!(
        open(&mut &none[..], &Limits::default()),
        Err(Error::NoMovie)
    );
}
