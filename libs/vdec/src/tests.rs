extern crate std;

use alloc::vec;
use alloc::vec::Vec;
use std::println;

use crate::annexb;
use crate::bits::{BitWriter, nal};
use crate::canvas::{self, Entry};
use crate::check::{self, Source, Stop};
use crate::driver::{Decoder, Next};
use crate::io::Io;
use crate::layout::{self, Geometry};
use crate::protocol;
use crate::regs::*;
use crate::session::{Config, Error};
use crate::sim::reader::{self, ReadError};
use crate::sim::{Options, Sim};
use crate::stream::{self, Offsets, Stamps};
use crate::synth::{self, Kind, Model, Spec};

const BASE: u32 = 0x1000_0000;
const MEM: u32 = 48 << 20;

fn sim() -> (Sim, Vec<u8>) {
    let fw = Sim::fake_firmware();
    (Sim::new(BASE, MEM, &fw), fw)
}

fn cfg() -> Config {
    Config {
        fifo_size: 4 << 20,
        ..Config::default()
    }
}

#[test]
fn exp_golomb_and_emulation_prevention() {
    let mut w = BitWriter::new();
    w.ue(0);
    w.ue(1);
    w.ue(3);
    w.se(-1);
    w.se(2);
    // 1 010 00100 011 00100 -> 1010 0010 0011 0010 0(000 0000)
    assert_eq!(w.finish(), [0b1010_0010, 0b0011_0010, 0]);
    let mut out = Vec::new();
    nal(&mut out, 0x65, &[0, 0, 0, 0, 1, 0, 0, 3, 7, 0, 0]);
    assert_eq!(
        out,
        [0, 0, 0, 1, 0x65, 0, 0, 3, 0, 0, 3, 1, 0, 0, 3, 3, 7, 0, 0]
    );
    assert_eq!(
        annexb::unescape(&out[5..]),
        [0, 0, 0, 0, 1, 0, 0, 3, 7, 0, 0]
    );
}

const SPECS: &[Spec] = &[
    Spec::new(16, 16, 1, 1, 1),
    Spec::new(176, 144, 24, 10, 2),
    Spec::new(100, 72, 20, 7, 3),
    Spec::new(1280, 720, 6, 4, 4),
    Spec::new(1920, 1080, 3, 2, 5),
    Spec::new(176, 144, 12, 5, 6).without_deblocking(),
];

/// The independent reader decodes every generated stream to exactly the generator's model.
#[test]
fn generator_matches_the_independent_reader() {
    for &spec in SPECS {
        let s = synth::stream(spec).unwrap();
        let (sps, pics) = reader::decode(&s).unwrap_or_else(|e| panic!("{spec:?}: {e:?}"));
        assert_eq!((sps.width(), sps.height()), (spec.width, spec.height));
        assert_eq!(pics.len() as u32, spec.pictures);
        let mut m = Model::new(spec).unwrap();
        for (i, p) in pics.iter().enumerate() {
            assert!(m.advance());
            assert!(
                p.y == m.y && p.cb == m.cb && p.cr == m.cr,
                "{spec:?} picture {i}"
            );
        }
        assert!(!m.advance());
        let kinds: Vec<Kind> = (0..spec.pictures).map(|i| spec.kind(i)).collect();
        println!(
            "{}x{}: {} bytes, {:?}",
            spec.width,
            spec.height,
            s.len(),
            &kinds[..kinds.len().min(8)]
        );
    }
}

/// Partial and skip pictures really change and keep samples (the stream is not trivial).
#[test]
fn pictures_differ_as_designed() {
    let spec = Spec::new(176, 144, 4, 10, 9);
    let mut m = Model::new(spec).unwrap();
    let mut hashes = Vec::new();
    while m.advance() {
        hashes.push(m.hash());
    }
    // 0 IDR, 1 partial, 2 skip (same as 1), 3 partial.
    assert_ne!(hashes[0], hashes[1]);
    assert_eq!(hashes[1], hashes[2]);
    assert_ne!(hashes[2], hashes[3]);
}

#[test]
fn the_reader_refuses_what_is_outside_the_subset() {
    let s = synth::stream(Spec::new(32, 32, 2, 10, 1)).unwrap();
    let us = annexb::units(&s);
    assert_eq!(us.len(), 4);
    let mut rd = reader::Reader::new();
    // A slice before its parameter sets.
    assert_eq!(rd.nal(us[2].bytes), Err(ReadError::NoParams));
    // A changed profile byte.
    let mut sps = us[0].bytes.to_vec();
    sps[1] = 77;
    assert_eq!(rd.nal(&sps), Err(ReadError::Value("profile_idc", 77)));
    // A slice cut short.
    rd.nal(us[0].bytes).unwrap();
    rd.nal(us[1].bytes).unwrap();
    let cut = &us[2].bytes[..us[2].bytes.len() / 2];
    assert!(rd.nal(cut).is_err());
}

#[test]
fn eos_stream_is_a_complete_16x16_sequence() {
    let e = synth::eos_stream();
    let (sps, pics) = reader::decode(&e).unwrap();
    assert_eq!((sps.width(), sps.height(), pics.len()), (16, 16, 1));
    println!("end-of-stream stream: {} bytes", e.len());
    assert!(e.len() < stream::MIN_PACKET as usize);
}

#[test]
fn access_units_split_at_pictures() {
    let spec = Spec::new(100, 72, 9, 4, 1);
    let s = synth::stream(spec).unwrap();
    let aus = annexb::access_units(&s);
    assert_eq!(aus.len(), 9);
    assert_eq!(aus[0].0, 0);
    assert_eq!(aus.last().unwrap().1, s.len());
    for w in aus.windows(2) {
        assert_eq!(w[0].1, w[1].0);
    }
    // The first holds SPS, PPS and the IDR slice.
    let kinds: Vec<u8> = annexb::units(&s[aus[0].0..aus[0].1])
        .iter()
        .map(|u| u.kind())
        .collect();
    assert_eq!(kinds, [7, 8, 5]);
}

#[test]
fn layout_numbers_of_b4() {
    let g720 = Geometry::from_scratch(80 | (80 * 45) << 8 | 3 << 24, 0).unwrap();
    assert_eq!((g720.width(), g720.height(), g720.max_refs), (1280, 720, 4));
    assert_eq!(g720.luma_size(), 942_080);
    assert_eq!(g720.chroma_size(), 471_040);
    assert_eq!(g720.mv_size() / 4, 368_640);
    assert_eq!(g720.pictures(), 9);
    let g1080 = Geometry::from_scratch(120 | (120 * 68) << 8 | 3 << 24, 8).unwrap();
    assert_eq!((g1080.width(), g1080.height()), (1920, 1080));
    assert_eq!(g1080.luma_size(), 2_088_960);
    assert_eq!(g1080.mv_size() / 4, 783_360);
    assert_eq!(g1080.config_word(9), 4 << 24 | 9 << 16 | 3 << 8);
    let g = Geometry::from_scratch(7 | (7 * 5) << 8, 8 | 12 << 16).unwrap();
    assert_eq!(
        (g.width(), g.height(), g.pitch(), g.luma_lines()),
        (100, 72, 128, 96)
    );
    assert!(Geometry::from_scratch(0, 0).is_err());
    assert!(Geometry::from_scratch(7 | 36 << 8, 0).is_err());
    assert!(Geometry::from_scratch(7 | 35 << 8, 16).is_err());
    // 16 references at 1080p: 21 pictures; at most 24.
    let g = Geometry::from_scratch(120 | (120 * 68) << 8 | 30 << 24, 0).unwrap();
    assert_eq!(g.pictures(), 24);
}

#[test]
fn canvas_words_match_the_bench() {
    // The OSD's entry U-Boot left (measured): 0x7FC6_C000, stride 5120, 720 lines, no swap.
    let e = Entry {
        addr: 0x7FC6_C000,
        stride: 5120,
        height: 720,
        endian: 0,
    };
    assert_eq!(e.words(), (0x0FF8_D800, 0x0005_A050));
    assert_eq!(Entry::from_words(0x0FF8_D800, 0x0005_A050), e);
    let d = Entry {
        endian: canvas::ENDIAN_SWAP64,
        ..e
    };
    assert_eq!(d.words().1, 0x0005_A050 | 7 << 26);
    assert_eq!(canvas::picture(0), (0x80, 0x81));
    assert_eq!(canvas::picture(23), (0xAE, 0xAF));
    assert_eq!(canvas::anc_word(1), 0x0083_8382);
}

#[test]
fn protocol_words() {
    assert_eq!(protocol::command(0x0302), protocol::Command::FramesReady(3));
    assert_eq!(protocol::command(1), protocol::Command::SrcChange);
    let f = protocol::frame(0x1234_0205, 0xABCD_0042, 0);
    assert_eq!((f.index, f.error, f.offset), (5, true, 0x0042_1234));
    let f = protocol::frame(0x1234_00A5, 0xABCD_0042, 1);
    assert_eq!(
        (f.index, f.structure, f.error, f.offset),
        (5, 5, false, 0xABCD_1234)
    );
}

#[test]
fn stream_framing_and_stamps() {
    assert_eq!(stream::padded(1), 4096);
    assert_eq!(stream::padded(5000), 5000);
    assert_eq!(stream::padded(5001), 5008);
    assert_eq!(stream::control(4096), 0x0010_0023);
    assert_eq!(stream::fetch_cmd(4096), 0x3800_1200);
    assert_eq!(
        stream::free_space(1 << 20, 1000, 24),
        (1 << 20) - 1024 - 6144
    );
    assert_eq!(stream::free_space(4096, 1000, 0), 0);
    let mut o = Offsets::new(0x1000_0000, 0x10_0000);
    assert_eq!(o.at(0x1000_0000), 0);
    assert_eq!(o.at(0x1008_0000), 0x8_0000);
    assert_eq!(o.at(0x1000_1000), 0x10_1000);
    let mut s = Stamps::new();
    s.push(0, 10);
    s.push(5000, 11);
    s.push(9000, 12);
    assert_eq!(s.find(5100), Some(11));
    assert_eq!(s.find(4000), Some(10));
    assert_eq!(s.find(9000), Some(12));
    // Out of order (B pictures): an earlier packet after a later one.
    assert_eq!(s.find(9500), Some(12));
    assert_eq!(s.find(100), Some(10));
    let mut e = Stamps::new();
    e.push(5000, 1);
    assert_eq!(e.find(4000), None);
    // Across the 32-bit wrap of the reported offset.
    let mut s = Stamps::new();
    s.push(0xFFFF_F000, 1);
    s.push(0x1_0000_0800, 2);
    assert_eq!(s.find(0x0000_0100), Some(1));
    assert_eq!(s.find(0x0000_0900), Some(2));
}

fn run_ok(sim: &mut Sim, fw: &[u8], cfg: Config, spec: Spec) -> check::Report {
    let r = check::run(sim, fw, cfg, &Source::Generated(spec));
    println!("{}", check::summary("sim", &r));
    assert!(r.pass(), "{:?}", r);
    assert_eq!(sim.violations, Vec::<alloc::string::String>::new());
    r
}

/// The whole session against the simulated decoder, every picture compared, twice per size in
/// one simulator (a second session after a close), everything given back.
#[test]
fn sessions_decode_every_picture() {
    let (mut sim, fw) = sim();
    for &spec in SPECS.iter().filter(|s| s.width < 1920) {
        for _ in 0..2 {
            let r = run_ok(&mut sim, &fw, cfg(), spec);
            // The stream's, and the end-of-stream's unless it is the same size (16x16).
            assert_eq!(r.stats.src_changes, if spec.width == 16 { 1 } else { 2 });
            assert!(!sim.powered() && !sim.running());
            assert_eq!(sim.allocated_bytes(), 0);
        }
    }
    // More pictures than output buffers: recycling kept it going.
    assert!(sim.pictures_decoded > 24);
}

/// The power-up order of B.3: clock, power, resets, isolation, firmware DMA, run, parser.
#[test]
fn start_sequence_order() {
    let (mut sim, fw) = sim();
    let d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    let pos = |r: Reg, v: Option<u32>| {
        sim.writes
            .iter()
            .position(|&(w, x)| w == r && v.is_none_or(|v| v == x))
            .unwrap_or_else(|| panic!("{} not written", r.name))
    };
    let clk = pos(HHI_VDEC_CLK_CNTL, Some(0x300));
    let sleep = pos(AO_RTI_GEN_PWR_SLEEP0, None);
    let reset = pos(DOS_SW_RESET0, Some(0xFFFF_FFFC));
    let iso = pos(AO_RTI_GEN_PWR_ISO0, None);
    let dma = pos(IMEM_DMA_CTRL, Some(IMEM_DMA_START));
    let g = pos(AV_SCRATCH_G, None);
    let mpsr = pos(MPSR, Some(1));
    let parser = pos(PARSER_INT_ENABLE, Some(PARSER_INT_HOST_EN));
    assert!(
        clk < sleep
            && sleep < reset
            && reset < iso
            && iso < dma
            && dma < g
            && g < mpsr
            && mpsr < parser
    );
    assert_eq!(sim.reg(AO_RTI_GEN_PWR_SLEEP0), 0xFFFF_FEFD);
    assert_eq!(sim.reg(AV_SCRATCH_F) & 0x3C, 0x10);
    assert_eq!(sim.parser_resets, 1);
    d.close(&mut sim);
    // Back to the hand-over state.
    assert_eq!(sim.reg(AO_RTI_GEN_PWR_SLEEP0), 0xFFFF_FEFF);
    assert_eq!(sim.reg(AO_RTI_GEN_PWR_ISO0), 0xFFFF_FEFF);
    assert_eq!(sim.reg(HHI_VDEC_CLK_CNTL) & 0xFFF, 0x200);
    assert_eq!(sim.allocated_bytes(), 0);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

/// The freeze seen on the board: the stop isolated VDEC_1 while the decoder still had memory
/// transactions in flight, which hung the memory controller. The decoder's memory port is
/// closed (after the processors and their DMA stopped) before the isolation, and opened again
/// only once the isolation is off; a flush does both.
#[test]
fn memory_port_closed_around_isolation() {
    let (mut sim, fw) = sim();
    let d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    let after_open = sim.writes.len();
    assert_eq!(sim.reg(DMC_REQ_CTRL) & DMC_REQ_VDEC, DMC_REQ_VDEC);
    let (_, kept) = d.stop_keeping(&mut sim);
    let w = sim.writes[after_open..].to_vec();
    let at = |pred: &dyn Fn(&(Reg, u32)) -> bool, what: &str| {
        w.iter()
            .position(|x| pred(x))
            .unwrap_or_else(|| panic!("{what} not written"))
    };
    let mpsr = at(&|&(r, v)| r == MPSR && v == 0, "MPSR = 0");
    let port = at(&|&(r, v)| r == DMC_REQ_CTRL && v & DMC_REQ_VDEC == 0, "port closed");
    let iso = at(&|&(r, v)| r == AO_RTI_GEN_PWR_ISO0 && v & PWR_VDEC_1 != 0, "isolation");
    let sleep = at(&|&(r, v)| r == AO_RTI_GEN_PWR_SLEEP0 && v & PWR_VDEC_1 != 0, "sleep");
    assert!(mpsr < port && port < iso && iso < sleep);
    // Only the decoder's bit changed.
    assert_eq!(sim.reg(DMC_REQ_CTRL), !DMC_REQ_VDEC);
    let restart = sim.writes.len();
    let d = Decoder::open_with(&mut sim, &fw, cfg(), kept).unwrap();
    let w = sim.writes[restart..].to_vec();
    let iso_off = w
        .iter()
        .position(|&(r, v)| r == AO_RTI_GEN_PWR_ISO0 && v & PWR_VDEC_1 == 0)
        .unwrap();
    let open = w
        .iter()
        .position(|&(r, v)| r == DMC_REQ_CTRL && v & DMC_REQ_VDEC != 0)
        .unwrap();
    let run = w.iter().position(|&(r, v)| r == MPSR && v == 1).unwrap();
    assert!(iso_off < open && open < run);
    d.close(&mut sim);
    assert_eq!(sim.reg(DMC_REQ_CTRL), !DMC_REQ_VDEC);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}

#[test]
fn truncated_stream_ends_cleanly() {
    let (mut sim, fw) = sim();
    let spec = Spec::new(176, 144, 12, 6, 7);
    let s = synth::stream(spec).unwrap();
    let aus = annexb::access_units(&s);
    // Inside the second IDR picture's slice.
    let cut = (aus[6].0 + aus[6].1) / 2;
    let r = check::run(&mut sim, &fw, cfg(), &Source::Truncated(spec, cut));
    println!("{}", check::summary("truncated", &r));
    assert!(r.pass(), "{r:?}");
    assert_eq!(r.compared, 6);
    assert!(r.flagged >= 1);
    assert_eq!(sim.allocated_bytes(), 0);
    // A session after it works.
    run_ok(&mut sim, &fw, cfg(), spec);
}

#[test]
fn firmware_that_never_loads() {
    let (mut sim, fw) = sim();
    sim.opts.dma_never = true;
    match Decoder::open(&mut sim, &fw, cfg()) {
        Err(Error::FirmwareLoad(c)) => assert_ne!(c & IMEM_DMA_BUSY, 0),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("opened"),
    }
    assert!(!sim.powered());
    assert_eq!(sim.allocated_bytes(), 0);
    // Wrong file sizes are refused before anything is touched.
    assert!(matches!(
        Decoder::open(&mut sim, &fw[..100], cfg()),
        Err(Error::Firmware(_))
    ));
    assert!(matches!(
        Decoder::open(&mut sim, &vec![0; fw.len()], cfg()),
        Err(Error::Firmware(_))
    ));
}

#[test]
fn lost_parser_interrupt_is_a_timeout() {
    let (mut sim, fw) = sim();
    sim.opts.drop_parser_irq = true;
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Generated(Spec::new(64, 64, 4, 4, 1)),
    );
    assert!(
        matches!(r.stop, Some(Stop::Decoder(Error::ParserTimeout(..)))),
        "{r:?}"
    );
    assert!(!r.dump.is_empty());
    assert!(!sim.powered());
    assert_eq!(sim.allocated_bytes(), 0);
}

#[test]
fn fatal_error_is_reported() {
    let (mut sim, fw) = sim();
    sim.opts.fatal_at = Some(3);
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Generated(Spec::new(64, 64, 8, 4, 1)),
    );
    assert_eq!(r.stop, Some(Stop::Decoder(Error::Fatal)));
    assert_eq!(r.pictures, 3);
    assert_eq!(sim.allocated_bytes(), 0);
}

#[test]
fn wrong_crop_is_caught() {
    let (mut sim, fw) = sim();
    sim.opts.crop_skew = 2;
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Generated(Spec::new(64, 64, 2, 4, 1)),
    );
    assert_eq!(
        r.stop,
        Some(Stop::Size {
            width: 62,
            height: 62
        })
    );
}

#[test]
fn batches_and_more_references() {
    let (mut sim, fw) = sim();
    sim.opts.batch = 3;
    sim.opts.refs_field = 3;
    // Enough data for stream offsets beyond 16 bits and the ring to wrap.
    let r = run_ok(
        &mut sim,
        &fw,
        Config {
            fifo_size: 256 << 10,
            ..cfg()
        },
        Spec::new(176, 144, 40, 5, 3),
    );
    assert_eq!(r.stats.src_changes, 2);
    assert!(r.stats.bytes > 0x1_0000);
}

/// A client holding every picture stops the firmware; feeding then times out (back-pressure)
/// instead of failing, and releasing lets it go on.
#[test]
fn back_pressure() {
    let (mut sim, fw) = sim();
    let mut d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    let spec = Spec::new(64, 48, 30, 30, 1);
    let s = synth::stream(spec).unwrap();
    let aus = annexb::access_units(&s);
    let mut held = Vec::new();
    let mut fed = 0;
    for (i, &(b, e)) in aus.iter().enumerate() {
        if !d.feed(&mut sim, &s[b..e], i as u64, 50_000).unwrap() {
            break;
        }
        fed += 1;
        while let Next::Picture(p) = d.next(&mut sim, 0).unwrap() {
            held.push(p.index);
        }
    }
    // 6 pictures (1 reference + 5): all held, the firmware stalled, the ring not full: the feed
    // goes on until the ring holds everything... so drain what remains and check the stall.
    while let Next::Picture(p) = d.next(&mut sim, 1_000).unwrap() {
        held.push(p.index);
    }
    assert_eq!(held.len(), 6, "fed {fed}");
    for i in held.drain(..) {
        d.release(&mut sim, i).unwrap();
    }
    let mut more = 0;
    while let Next::Picture(p) = d.next(&mut sim, 1_000).unwrap() {
        d.release(&mut sim, p.index).unwrap();
        more += 1;
    }
    assert!(more > 0);
    // Releasing twice is the client's error, not a crash.
    assert!(matches!(d.release(&mut sim, 0), Err(Error::Book(_))));
    d.close(&mut sim);
    assert_eq!(sim.allocated_bytes(), 0);
}

#[test]
fn memory_shortage_is_an_error() {
    let fw = Sim::fake_firmware();
    // Room for the fixed buffers, not for 720p pictures.
    let mut sim = Sim::new(BASE, 8 << 20, &fw);
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Generated(Spec::new(1280, 720, 2, 2, 1)),
    );
    assert!(
        matches!(r.stop, Some(Stop::Decoder(Error::Memory(_)))),
        "{r:?}"
    );
    assert_eq!(sim.allocated_bytes(), 0);
    // A workspace below 16 MiB is refused.
    let mut sim = Sim::new(0x10_0000, 32 << 20, &fw);
    let mut c = cfg();
    c.fifo_size = 1 << 20;
    assert!(matches!(
        Decoder::open(&mut sim, &fw, c),
        Err(Error::WorkspaceLow(_))
    ));
}

#[test]
fn layout_fixed_bytes() {
    assert_eq!(
        layout::fixed_bytes(16 << 20),
        (16 << 20) + 0x1E_E000 + 8192 + 20480
    );
}

#[test]
fn clip_source_with_hashes() {
    // The generator's stream as a "clip": its model's hashes are the expected values.
    let (mut sim, fw) = sim();
    let spec = Spec::new(176, 144, 8, 4, 11);
    let s = synth::stream(spec).unwrap();
    let mut m = Model::new(spec).unwrap();
    let mut hashes = Vec::new();
    while m.advance() {
        hashes.push(m.hash());
    }
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Clip {
            stream: &s,
            hashes: &hashes,
            width: 176,
            height: 144,
        },
    );
    assert!(r.pass(), "{r:?}");
    hashes[5] ^= 1;
    let r = check::run(
        &mut sim,
        &fw,
        cfg(),
        &Source::Clip {
            stream: &s,
            hashes: &hashes,
            width: 176,
            height: 144,
        },
    );
    assert!(!r.pass());
    assert_eq!(r.mismatch.map(|m| (m.picture, m.plane)), Some((5, 2)));
}

#[test]
fn options_default() {
    let o = Options::default();
    assert_eq!(o.batch, 0);
    let _ = Kind::Idr;
}

#[test]
fn the_committed_firmware_is_the_tested_file() {
    use vibe_crypto::hash::{Hash, Sha256};
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../firmware/amlogic/meson/vdec/g12a_h264.bin");
    let fw = std::fs::read(p).unwrap();
    assert_eq!(Sha256::digest(&fw), crate::firmware::SHA256);
    let f = crate::firmware::split(&fw).unwrap();
    assert_eq!((f.imem.len(), f.ext.len()), (16_384, 20_480));
}

#[test]
fn committed_clips_and_their_hashes() {
    let d = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    for name in ["x264-baseline", "x264-high"] {
        let text = std::fs::read_to_string(d.join(std::format!("{name}.fnv"))).unwrap();
        let (w, h, hs) = check::parse_hashes(&text).unwrap();
        assert_eq!((w, h, hs.len()), (320, 180, 30));
        let clip = std::fs::read(d.join(std::format!("{name}.h264"))).unwrap();
        // Every picture is its own access unit (one slice per picture here).
        assert_eq!(annexb::access_units(&clip).len(), 30, "{name}");
    }
    assert_eq!(
        check::parse_hashes("2x2 1\n00000000000000ff\n"),
        Some((2, 2, vec![0xFF]))
    );
    assert_eq!(check::parse_hashes("2x2 2\n00000000000000ff\n"), None);
    assert_eq!(check::parse_hashes("2x 1\n0\n"), None);
}
/// A parser interrupt left from an earlier session is not taken for the new session's first
/// packet (on the board it made the next fetch start while the parser was still busy).
#[test]
fn stale_interrupts_are_dropped_at_start() {
    let (mut sim, fw) = sim();
    sim.inject_parser_irq();
    run_ok(&mut sim, &fw, cfg(), Spec::new(176, 144, 6, 3, 1));
}
/// A client slower than the drain's quiet time between pictures still gets every picture:
/// events that came meanwhile are handled before the decoder is judged quiet.
#[test]
fn slow_client_gets_every_picture() {
    let (mut sim, fw) = sim();
    let spec = Spec::new(176, 144, 12, 5, 4);
    let s = synth::stream(spec).unwrap();
    let mut d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    for (i, &(b, e)) in annexb::access_units(&s).iter().enumerate() {
        assert!(d.feed(&mut sim, &s[b..e], i as u64, 1_000_000).unwrap());
    }
    assert!(d.drain(&mut sim, 1_000_000).unwrap());
    let mut got = 0;
    loop {
        sim.sleep_us(100_000);
        match d.next(&mut sim, 200_000).unwrap() {
            Next::Picture(p) => {
                got += 1;
                d.release(&mut sim, p.index).unwrap();
            }
            Next::End => break,
            Next::Pending => panic!("pending"),
        }
    }
    assert_eq!(got, 12);
    d.close(&mut sim);
}

fn picture_hash(sim: &mut Sim, p: &crate::session::Picture) -> u64 {
    let mut h = crate::hash::Fnv::new();
    let mut row = vec![0u8; p.width as usize];
    for y in 0..p.height {
        sim.mem_read(p.pa + p.luma_offset + y * p.pitch, &mut row);
        h.write(&row);
    }
    let mut row = vec![0u8; synth::nv12_chroma_bytes(p.width)];
    for y in 0..p.height.div_ceil(2) {
        sim.mem_read(p.pa + p.chroma_offset + y * p.pitch, &mut row);
        h.write(&row);
    }
    h.finish()
}

/// A flush for a seek: the session stops keeping its picture buffers (one still held by the
/// client), the next one starts with them, gets the same blocks back for the same stream and
/// decodes it from the start exactly; at the end nothing is left. Kept buffers of another size
/// are freed and new ones allocated.
#[test]
fn flush_keeps_the_pictures() {
    let (mut sim, fw) = sim();
    let spec = Spec::new(176, 144, 12, 4, 8);
    let s = synth::stream(spec).unwrap();
    let aus = annexb::access_units(&s);
    let mut want = Vec::new();
    let mut m = Model::new(spec).unwrap();
    while m.advance() {
        want.push(m.hash());
    }
    let mut d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    for (i, &(b, e)) in aus[..6].iter().enumerate() {
        assert!(d.feed(&mut sim, &s[b..e], i as u64, 1_000_000).unwrap());
    }
    let mut held = None;
    while let Next::Picture(p) = d.next(&mut sim, 10_000).unwrap() {
        if held.is_none() {
            held = Some(p);
        } else {
            d.release(&mut sim, p.index).unwrap();
        }
    }
    assert!(held.is_some());
    let blocks: Vec<_> = d.session().picture_blocks().unwrap().1.to_vec();
    let (_, kept) = d.stop_keeping(&mut sim);
    let kept = kept.unwrap();
    assert_eq!(kept.pictures, blocks);
    assert!(!sim.powered());
    let kept_bytes: u64 =
        kept.pictures.iter().map(|b| b.size as u64).sum::<u64>() + kept.mv.size as u64;
    assert_eq!(sim.allocated_bytes(), kept_bytes);
    let mut d = Decoder::open_with(&mut sim, &fw, cfg(), Some(kept)).unwrap();
    let mut got = 0;
    for (i, &(b, e)) in aus.iter().enumerate() {
        assert!(d.feed(&mut sim, &s[b..e], i as u64, 1_000_000).unwrap());
        while let Next::Picture(p) = d.next(&mut sim, 0).unwrap() {
            assert_eq!(
                picture_hash(&mut sim, &p),
                want[p.timestamp.unwrap() as usize]
            );
            d.release(&mut sim, p.index).unwrap();
            got += 1;
        }
    }
    assert!(d.drain(&mut sim, 1_000_000).unwrap());
    loop {
        match d.next(&mut sim, 200_000).unwrap() {
            Next::Picture(p) => {
                assert_eq!(
                    picture_hash(&mut sim, &p),
                    want[p.timestamp.unwrap() as usize]
                );
                d.release(&mut sim, p.index).unwrap();
                got += 1;
            }
            Next::End => break,
            Next::Pending => panic!("pending"),
        }
    }
    assert_eq!(got, 12);
    assert_eq!(d.session().picture_blocks().unwrap().1, &blocks[..]);
    // Another size: the kept buffers go, new ones come.
    let (_, kept) = d.stop_keeping(&mut sim);
    let other = Spec::new(320, 176, 4, 4, 9);
    let s2 = synth::stream(other).unwrap();
    let mut d = Decoder::open_with(&mut sim, &fw, cfg(), kept).unwrap();
    for (i, &(b, e)) in annexb::access_units(&s2).iter().enumerate() {
        assert!(d.feed(&mut sim, &s2[b..e], i as u64, 1_000_000).unwrap());
        while let Next::Picture(p) = d.next(&mut sim, 0).unwrap() {
            d.release(&mut sim, p.index).unwrap();
        }
    }
    let (g, _) = d.session().picture_blocks().unwrap();
    assert_eq!((g.width(), g.height()), (320, 176));
    d.close(&mut sim);
    assert_eq!(sim.allocated_bytes(), 0);
    // Stopped before the size was known: nothing to keep, nothing left.
    let d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    let (_, kept) = d.stop_keeping(&mut sim);
    assert!(kept.is_none());
    assert_eq!(sim.allocated_bytes(), 0);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
}
/// A flush after a drained stream (the end reached, then a seek back): the kept buffers decode
/// the stream again, one picture held by the client throughout.
#[test]
fn flush_after_the_end() {
    let (mut sim, fw) = sim();
    let spec = Spec::new(176, 144, 12, 4, 8);
    let s = synth::stream(spec).unwrap();
    let aus = annexb::access_units(&s);
    let mut d = Decoder::open(&mut sim, &fw, cfg()).unwrap();
    for (i, &(b, e)) in aus.iter().enumerate() {
        assert!(d.feed(&mut sim, &s[b..e], i as u64, 1_000_000).unwrap());
        while let Next::Picture(p) = d.next(&mut sim, 0).unwrap() {
            d.release(&mut sim, p.index).unwrap();
        }
    }
    assert!(d.drain(&mut sim, 1_000_000).unwrap());
    loop {
        match d.next(&mut sim, 200_000).unwrap() {
            Next::Picture(p) => d.release(&mut sim, p.index).unwrap(),
            Next::End => break,
            Next::Pending => panic!("pending"),
        }
    }
    let (_, kept) = d.stop_keeping(&mut sim);
    let mut d = Decoder::open_with(&mut sim, &fw, cfg(), kept).unwrap();
    let mut got = Vec::new();
    for (i, &(b, e)) in aus[..4].iter().enumerate() {
        assert!(
            d.feed(&mut sim, &s[b..e], 100 + i as u64, 1_000_000)
                .unwrap()
        );
        while let Next::Picture(p) = d.next(&mut sim, 0).unwrap() {
            if !got.is_empty() {
                d.release(&mut sim, p.index).unwrap();
            }
            got.push(p.timestamp);
        }
    }
    assert!(d.drain(&mut sim, 1_000_000).unwrap());
    loop {
        match d.next(&mut sim, 200_000).unwrap() {
            Next::Picture(p) => {
                d.release(&mut sim, p.index).unwrap();
                got.push(p.timestamp);
            }
            Next::End => break,
            Next::Pending => panic!("pending"),
        }
    }
    assert_eq!(got, [Some(100), Some(101), Some(102), Some(103)]);
    assert!(sim.violations.is_empty(), "{:?}", sim.violations);
    d.close(&mut sim);
    assert_eq!(sim.allocated_bytes(), 0);
}
