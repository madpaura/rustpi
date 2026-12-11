//! Host tests: the SD and eMMC sequences against simulated cards, block transfers with their
//! data compared, error paths, the MBR rule and the grow, and the Amlogic register words
//! against the fact sheet's numbers (`docs/bpi-m5-net-mmc.md` Part B).

extern crate std;

use std::vec;
use std::vec::Vec;

use crate::card::{self, Cid, ExtCsd, Scr, r1};
use crate::cmd::{Command, Error, Host, Resp};
use crate::init::{Config, Kind, Step, init_mmc, init_sd};
use crate::io::{self, CheckError, Grown};
use crate::mbr;
use crate::meson::{self, Style};
use crate::sim::{Model, Sim, set_bits};

/// The Raspberry Pi SDHOST's settings (`kernel/src/drivers/sdhost.rs`).
const PI: Config = Config {
    max_hz: 25_000_000,
    bus_width: 4,
    high_speed: false,
    read_scr: false,
    op_cond_timeout_ms: 1000,
    op_cond_period_us: 1000,
    mmc_rca: 1,
};

/// The Banana Pi SD slot's (`kernel/src/drivers/meson_mmc.rs`, high speed asked for).
const M5_SD: Config = Config {
    max_hz: 35_000_000,
    bus_width: 4,
    high_speed: true,
    read_scr: true,
    op_cond_timeout_ms: 2000,
    op_cond_period_us: 10_000,
    mmc_rca: 1,
};

const M5_EMMC: Config = Config {
    max_hz: 52_000_000,
    bus_width: 8,
    high_speed: true,
    read_scr: false,
    op_cond_timeout_ms: 1000,
    op_cond_period_us: 4000,
    mmc_rca: 1,
};

fn init(sim: &mut Sim, cfg: &Config) -> Result<crate::Card, crate::InitError> {
    let mut seen = Vec::new();
    let r = if matches!(sim.model, Model::Mmc { .. }) {
        init_mmc(sim, cfg, &mut |s| seen.push(s))
    } else {
        init_sd(sim, cfg, &mut |s| seen.push(s))
    };
    if let Ok(c) = &r {
        // Every successful run reports its clock and width.
        assert!(seen.iter().any(|s| matches!(s, Step::Clock { .. })));
        assert!(
            seen.iter()
                .any(|s| matches!(s, Step::BusWidth(w) if *w == c.bus_width))
        );
    }
    r
}

/// Indices of the commands the host sent, in order.
fn indices(sim: &Sim) -> Vec<u8> {
    sim.log.iter().map(|&(i, _)| i).collect()
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3] ^ seed)
        .collect()
}

// ---- SD initialisation ---------------------------------------------------------------------

#[test]
fn sdhc_initialises_as_the_pi_does() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.op_busy = 5;
    let c = init(&mut sim, &PI).unwrap();
    assert_eq!(
        c.kind,
        Kind::Sd {
            v2: true,
            high_capacity: true
        }
    );
    assert_eq!((c.blocks, c.block_addressed, c.rca), (32768, true, 0xB368));
    assert_eq!(
        (c.bus_width, c.clock_hz, c.high_speed),
        (4, 25_000_000, false)
    );
    // The Pi's exact order: CMD0, CMD8, (CMD55 ACMD41)*, CMD2, CMD3, CMD9, CMD7, CMD55 ACMD6.
    let seq = indices(&sim);
    assert_eq!(&seq[..2], &[0, 8]);
    let rest: Vec<u8> = seq[2..]
        .iter()
        .copied()
        .skip_while(|&i| i == 55 || i == 41)
        .collect();
    assert_eq!(rest, [2, 3, 9, 7, 55, 6]);
    assert_eq!(seq.iter().filter(|&&i| i == 41).count(), 6);
    // HCS asked for, with the 2.7..3.6 V window; CMD8's 0x1AA.
    assert!(sim.log.contains(&(8, 0x1AA)));
    assert!(sim.log.contains(&(41, 0x40FF_8000)));
    assert!(sim.log.contains(&(9, 0xB368_0000)));
    assert!(sim.log.contains(&(6, 2)));
    assert_eq!((sim.width, sim.clock), (4, 25_000_000));
    let cid = c.cid();
    assert_eq!(
        (cid.mid, cid.oid, &cid.name[..5]),
        (3, *b"SD", &b"SU16G"[..])
    );
    assert_eq!(
        (cid.serial, cid.year, cid.month, cid.rev),
        (0x1234_5678, 2019, 5, 0x80)
    );
    assert_eq!(
        std::format!("{}", cid),
        "manufacturer 0x03, OEM \"SD\", product \"SU16G\" rev 8.0, serial 0x12345678, made 2019-05"
    );
}

#[test]
fn sdsc_is_byte_addressed_and_gets_cmd16() {
    let mut sim = Sim::new(Model::SdV2Sdsc, 32768);
    let c = init(&mut sim, &PI).unwrap();
    assert_eq!(c.kind_name(), "SDSC");
    assert!(!c.block_addressed);
    assert_eq!(c.blocks, 32768);
    assert!(sim.log.contains(&(16, 512)));
    // Block 3 is byte 1536.
    let mut b = [0u8; 512];
    io::read(&mut sim, &c, 3, &mut b).unwrap();
    assert_eq!(sim.data_cmds.last(), Some(&(17, 1536, 1)));
}

#[test]
fn version_1_card_without_cmd8() {
    let mut sim = Sim::new(Model::SdV1, 16384);
    let mut seen = Vec::new();
    let c = init_sd(&mut sim, &PI, &mut |s| seen.push(s)).unwrap();
    assert_eq!(
        c.kind,
        Kind::Sd {
            v2: false,
            high_capacity: false
        }
    );
    assert!(matches!(seen[0], Step::IfCond { v2: false }));
    // No HCS for a version 1 card.
    assert!(sim.log.contains(&(41, 0x00FF_8000)));
    assert!(
        !sim.log
            .iter()
            .any(|&(i, a)| i == 41 && a & card::OCR_CCS != 0)
    );
    assert_eq!(c.blocks, 16384);
}

#[test]
fn a_card_busy_for_a_while_then_ready_and_one_busy_forever() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.op_busy = 400;
    let mut seen = Vec::new();
    let c = init_sd(&mut sim, &PI, &mut |s| seen.push(s)).unwrap();
    let Some(Step::OpCond { tries, ms, .. }) = seen
        .iter()
        .find(|s| matches!(s, Step::OpCond { .. }))
        .copied()
    else {
        panic!("no OpCond step")
    };
    assert_eq!(tries, 401);
    assert!(ms < 1000, "{ms}");
    assert_eq!(c.blocks, 32768);
    // Past the timeout: refused as busy, not "no card".
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.op_busy = 100_000;
    let e = init(&mut sim, &PI).unwrap_err();
    assert_eq!((e.step, e.error), ("ACMD41", Error::Busy));
    assert!(!e.no_card());
    // It slept between tries: about the timeout in simulated time, not a spin.
    assert!(sim.now >= 1_000_000 && sim.now < 1_200_000, "{}", sim.now);
}

#[test]
fn an_empty_slot_is_no_card() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.removed = true;
    let e = init(&mut sim, &PI).unwrap_err();
    assert_eq!((e.step, e.error), ("ACMD41", Error::NoResponse));
    assert!(e.no_card());
}

#[test]
fn cmd8_errors() {
    // A wrong echo: not a card we can drive.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.bad_cmd8_echo = true;
    let e = init(&mut sim, &PI).unwrap_err();
    assert_eq!((e.step, e.error), ("CMD8", Error::BadResponse(0x1A5)));
    // A CRC error is an error, not a version 1 card.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.fail_once.push((8, Error::ResponseCrc));
    let e = init(&mut sim, &PI).unwrap_err();
    assert_eq!((e.step, e.error), ("CMD8", Error::ResponseCrc));
    // A timeout later in the sequence names its step.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.fail_once.push((9, Error::NoResponse));
    assert_eq!(init(&mut sim, &PI).unwrap_err().step, "CMD9");
}

#[test]
fn acmd41_errors_are_retried() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.fail_once.push((41, Error::ResponseCrc));
    sim.fail_once.push((55, Error::NoResponse));
    assert!(init(&mut sim, &PI).is_ok());
}

#[test]
fn sd_with_scr_and_high_speed_on_the_m5() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    let mut seen = Vec::new();
    let c = init_sd(&mut sim, &M5_SD, &mut |s| seen.push(s)).unwrap();
    let scr = c.scr.unwrap();
    assert_eq!(
        (scr.version(), scr.four_bit(), scr.cmd23),
        ("3.0x", true, true)
    );
    assert!(c.high_speed && sim.card_hs);
    // High speed allows 50 MHz; the board says 35.
    assert_eq!(c.clock_hz, 35_000_000);
    assert!(seen.iter().any(|s| matches!(
        s,
        Step::Clock {
            asked: 35_000_000,
            got: 35_000_000
        }
    )));
    // SCR read at 1 bit before ACMD6; CMD6 check then switch.
    let seq = indices(&sim);
    let p51 = seq.iter().position(|&i| i == 51).unwrap();
    let p6a = seq.iter().rposition(|&i| i == 6).unwrap();
    assert!(p51 < p6a);
    assert!(sim.log.contains(&(6, 0x00FF_FFF1)) && sim.log.contains(&(6, 0x80FF_FFF1)));
    // Reads work at 35 MHz in high speed.
    let mut b = vec![0u8; 4096];
    io::read(&mut sim, &c, 100, &mut b).unwrap();
    // Without class 10 (no CMD6): default speed, 25 MHz.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.hs_capable = false;
    sim.rebuild();
    let c = init(&mut sim, &M5_SD).unwrap();
    assert_eq!((c.high_speed, c.clock_hz), (false, 25_000_000));
    assert!(
        !sim.log
            .iter()
            .any(|&(i, a)| i == 6 && a & 0x80 != 0 && a != 2)
    );
    // Without high speed asked for: never CMD6, 25 MHz.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    let cfg = Config {
        high_speed: false,
        ..M5_SD
    };
    let c = init(&mut sim, &cfg).unwrap();
    assert_eq!((c.high_speed, c.clock_hz), (false, 25_000_000));
    assert!(!sim.log.contains(&(6, 0x80FF_FFF1)));
}

#[test]
fn a_host_clock_faster_than_the_card_is_caught_by_the_sim() {
    // Guard of the simulator itself: 50 MHz without high speed corrupts data.
    let mut sim = Sim::new(Model::Sdhc, 32768);
    let c = init(&mut sim, &PI).unwrap();
    sim.set_clock(50_000_000);
    let mut b = [0u8; 512];
    assert_eq!(
        io::read(&mut sim, &c, 0, &mut b).unwrap_err().error,
        Error::DataCrc
    );
}

// ---- eMMC initialisation -------------------------------------------------------------------

#[test]
fn emmc_with_ext_csd_capacity_high_speed_and_8_bits() {
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.op_busy = 20;
    let mut seen = Vec::new();
    let c = init_mmc(&mut sim, &M5_EMMC, &mut |s| seen.push(s)).unwrap();
    assert_eq!(c.kind, Kind::Mmc);
    assert_eq!((c.blocks, c.block_addressed, c.rca), (65536, true, 1));
    assert_eq!(
        (c.bus_width, c.high_speed, c.clock_hz),
        (8, true, 52_000_000)
    );
    let ext = c.ext_csd.unwrap();
    assert_eq!(
        (ext.sectors, ext.rev, ext.partition_access()),
        (65536, 8, 0)
    );
    // CMD0, CMD1(0), CMD0, CMD1 loop with sector mode and the device's window, CMD2, CMD3
    // with RCA 1, CMD9, CMD7, CMD8 (EXT_CSD), switches.
    let seq = indices(&sim);
    assert_eq!(&seq[..4], &[0, 1, 0, 1]);
    assert_eq!(sim.log[1], (1, 0));
    assert!(sim.log.contains(&(1, 0x40FF_8000)));
    assert!(sim.log.contains(&(3, 0x0001_0000)));
    // HS_TIMING before BUS_WIDTH (the fact sheet's order), both as "write byte" switches.
    let hs = sim.log.iter().position(|&a| a == (6, 0x03B9_0100)).unwrap();
    let bw = sim.log.iter().position(|&a| a == (6, 0x03B7_0200)).unwrap();
    assert!(hs < bw);
    assert!(
        seen.iter()
            .any(|s| matches!(s, Step::BusTest { width: 8, ok: true }))
    );
    // No CMD16 on a sector-addressed device, no ACMD.
    assert!(!seq.contains(&16) && !seq.contains(&55));
    let cid = c.cid();
    assert_eq!(
        (cid.mid, cid.oid[1], &cid.name[..]),
        (0x15, 1, &b"8GTF4R"[..])
    );
    // Year 7 of a revision 8 device: 2020.
    assert_eq!((cid.year, cid.month, cid.serial), (2020, 3, 0xCAFE_BABE));
    // Data at 8 bits, 52 MHz.
    let w = pattern(8 * 512, 9);
    io::write(&mut sim, &c, 1000, &w).unwrap();
    let mut r = vec![0u8; w.len()];
    io::read(&mut sim, &c, 1000, &mut r).unwrap();
    assert_eq!(r, w);
}

#[test]
fn emmc_falls_back_to_4_bits_when_the_upper_lines_fail() {
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.broken_upper_lines = true;
    let mut seen = Vec::new();
    let c = init_mmc(&mut sim, &M5_EMMC, &mut |s| seen.push(s)).unwrap();
    assert_eq!(c.bus_width, 4);
    assert!(seen.iter().any(|s| matches!(
        s,
        Step::BusTest {
            width: 8,
            ok: false
        }
    )));
    assert!(
        seen.iter()
            .any(|s| matches!(s, Step::BusTest { width: 4, ok: true }))
    );
    // Back to 1 bit (BUS_WIDTH 0) between the two tries.
    assert!(sim.log.contains(&(6, 0x03B7_0000)));
    let mut b = vec![0u8; 1024];
    io::read(&mut sim, &c, 7, &mut b).unwrap();
}

#[test]
fn emmc_small_byte_addressed_and_four_bit_board() {
    let mut sim = Sim::new(Model::Mmc { sector: false }, 8192);
    let cfg = Config {
        bus_width: 4,
        ..M5_EMMC
    };
    let c = init(&mut sim, &cfg).unwrap();
    assert_eq!((c.block_addressed, c.blocks, c.bus_width), (false, 8192, 4));
    assert!(sim.log.contains(&(16, 512)));
    // The CMD1 loop asked for sector mode; the device answered byte mode.
    assert!(sim.log.contains(&(1, 0x40FF_8000)));
    let mut b = [0u8; 512];
    io::read(&mut sim, &c, 2, &mut b).unwrap();
    assert_eq!(sim.data_cmds.last(), Some(&(17, 1024, 1)));
}

#[test]
fn emmc_refusals() {
    // A boot partition selected: refused, never switched away.
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.ext_csd[179] = 0x49;
    let e = init(&mut sim, &M5_EMMC).unwrap_err();
    assert_eq!(e.step, "EXT_CSD");
    assert!(
        !sim.log
            .iter()
            .any(|&(i, a)| i == 6 && (a >> 16) & 0xFF == 179)
    );
    // No eMMC on the bus.
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.removed = true;
    let e = init(&mut sim, &M5_EMMC).unwrap_err();
    assert_eq!((e.step, e.error), ("CMD1", Error::NoResponse));
    // Busy past the timeout.
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.op_busy = 1_000_000;
    assert_eq!(init(&mut sim, &M5_EMMC).unwrap_err().error, Error::Busy);
    // A refused switch is the device's SWITCH_ERROR.
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    let c = init(&mut sim, &M5_EMMC).unwrap();
    let e = crate::init::switch(&mut sim, c.rca, 200, 1, 1000).unwrap_err();
    assert!(matches!(e, Error::CardStatus(s) if s & r1::SWITCH_ERROR != 0));
}

#[test]
fn emmc_without_high_speed_stays_at_legacy_clock() {
    let mut sim = Sim::new(Model::Mmc { sector: true }, 65536);
    sim.ext_csd[196] = 0;
    let c = init(&mut sim, &M5_EMMC).unwrap();
    assert!(!c.high_speed);
    // TRAN_SPEED 0x32: 25 MHz.
    assert_eq!(c.clock_hz, 25_000_000);
    assert!(
        !sim.log
            .iter()
            .any(|&(i, a)| i == 6 && (a >> 16) & 0xFF == 185)
    );
}

// ---- Block transfers -----------------------------------------------------------------------

#[test]
fn reads_and_writes_single_and_multiple_with_stops_and_chunks() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.max_blocks = 7;
    let c = init(&mut sim, &PI).unwrap();
    sim.data_cmds.clear();
    sim.log.clear();
    let w = pattern(20 * 512, 3);
    io::write(&mut sim, &c, 500, &w).unwrap();
    assert_eq!(sim.data_cmds, [(25, 500, 7), (25, 507, 7), (25, 514, 6)]);
    // Each multi-block write: CMD25, CMD12, then CMD13 until programmed.
    let seq = indices(&sim);
    assert_eq!(&seq[..2], &[25, 12]);
    assert_eq!(seq.iter().filter(|&&i| i == 12).count(), 3);
    assert_eq!(&sim.mem[500 * 512..520 * 512], &w[..]);
    let mut r = vec![0u8; w.len()];
    sim.data_cmds.clear();
    io::read(&mut sim, &c, 500, &mut r).unwrap();
    assert_eq!(r, w);
    assert_eq!(sim.data_cmds, [(18, 500, 7), (18, 507, 7), (18, 514, 6)]);
    // One block: CMD17 / CMD24, no stop.
    sim.log.clear();
    let one = pattern(512, 77);
    io::write(&mut sim, &c, 32767, &one).unwrap();
    let mut back = [0u8; 512];
    io::read(&mut sim, &c, 32767, &mut back).unwrap();
    assert_eq!(&back[..], &one[..]);
    assert!(!indices(&sim).contains(&12));
    assert!(indices(&sim).contains(&24) && indices(&sim).contains(&17));
    // The card is back in tran after all that.
    assert_eq!(sim.state, r1::TRAN);
}

#[test]
fn transfer_errors() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    let c = init(&mut sim, &PI).unwrap();
    let mut b = vec![0u8; 4 * 512];
    // Beyond the card: refused before anything is sent.
    let before = sim.log.len();
    let e = io::read(&mut sim, &c, 32766, &mut b).unwrap_err();
    assert_eq!((e.error, e.lba), (Error::OutOfRange, 32766));
    assert_eq!(sim.log.len(), before);
    assert_eq!(
        io::read(&mut sim, &c, 0, &mut b[..100]).unwrap_err().error,
        Error::OutOfRange
    );
    // Response timeout, response CRC, data CRC: reported with the request.
    for err in [Error::NoResponse, Error::ResponseCrc, Error::DataCrc] {
        sim.fail_once.push((18, err));
        let e = io::read(&mut sim, &c, 64, &mut b).unwrap_err();
        assert_eq!((e.error, e.lba, e.blocks, e.write), (err, 64, 4, false));
        io::recover(&mut sim, &c).unwrap();
    }
    sim.fail_once.clear();
    // A card that stays busy after a write.
    sim.stuck_busy = true;
    let e = io::write(&mut sim, &c, 10, &b[..512]).unwrap_err();
    assert_eq!(e.error, Error::Busy);
    sim.stuck_busy = false;
    io::recover(&mut sim, &c).unwrap();
    // Removed in the middle.
    sim.removed = true;
    let e = io::write(&mut sim, &c, 10, &b).unwrap_err();
    assert_eq!(e.error, Error::NoResponse);
    assert_eq!(io::recover(&mut sim, &c), Err(Error::NoResponse));
}

#[test]
fn recovery_stops_a_transfer_left_running() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    let c = init(&mut sim, &PI).unwrap();
    // A multi-block read without its stop (as after a host error).
    let mut b = vec![0u8; 1024];
    let r = sim.request(crate::Request {
        cmd: Command::new(18, 0, Resp::R1),
        data: Some(crate::Data {
            buf: crate::Buf::Read(&mut b),
            block_size: 512,
        }),
        stop: None,
    });
    assert!(r.is_ok());
    assert_eq!(sim.state, r1::DATA);
    // Anything but CMD12/13 goes unanswered now.
    assert_eq!(
        io::read(&mut sim, &c, 0, &mut b[..512]).unwrap_err().error,
        Error::NoResponse
    );
    sim.log.clear();
    io::recover(&mut sim, &c).unwrap();
    assert_eq!(indices(&sim)[..2], [13, 12]);
    assert_eq!(sim.state, r1::TRAN);
    io::read(&mut sim, &c, 0, &mut b[..512]).unwrap();
}

#[test]
fn wait_ready_takes_programming_into_account() {
    let mut sim = Sim::new(Model::Sdhc, 32768);
    sim.prg_polls = 50;
    let c = init(&mut sim, &PI).unwrap();
    let w = pattern(512, 1);
    io::write(&mut sim, &c, 5, &w).unwrap();
    // 50 polls in prg, then ready.
    assert!(sim.log.iter().filter(|&&(i, _)| i == 13).count() >= 51);
    assert_eq!(sim.state, r1::TRAN);
}

// ---- Self-check ----------------------------------------------------------------------------

fn card_with_mbr(model: Model) -> (Sim, crate::Card) {
    let mut sim = Sim::new(model, 65536);
    let mut s0 = pattern(512, 0x11);
    s0[446..510].fill(0);
    s0[510] = 0x55;
    s0[511] = 0xAA;
    sim.mem[..512].copy_from_slice(&s0);
    let chain = pattern(31 * 512, 0x22);
    sim.mem[512..32 * 512].copy_from_slice(&chain);
    let c = init(&mut sim, &M5_SD).unwrap();
    (sim, c)
}

#[test]
fn self_check_passes_on_a_good_card_and_catches_bad_paths() {
    let mut scratch = vec![0u8; io::CHECK_SCRATCH];
    let (mut sim, c) = card_with_mbr(Model::Sdhc);
    io::self_check(&mut sim, &c, &mut scratch).unwrap();
    assert!(sim.data_cmds.contains(&(18, 0, io::CHECK_BLOCKS as u32)));
    // Multi-block reads that differ from single ones.
    let (mut sim, c) = card_with_mbr(Model::Sdhc);
    sim.corrupt_multi = true;
    assert_eq!(
        io::self_check(&mut sim, &c, &mut scratch),
        Err(CheckError::MultiDiffers(1))
    );
    // Sector 0 that reads differently each time.
    let (mut sim, c) = card_with_mbr(Model::Sdhc);
    sim.flaky_lba0 = true;
    assert_eq!(
        io::self_check(&mut sim, &c, &mut scratch),
        Err(CheckError::MbrUnstable)
    );
    // No signature.
    let (mut sim, c) = card_with_mbr(Model::Sdhc);
    sim.mem[511] = 0;
    assert_eq!(
        io::self_check(&mut sim, &c, &mut scratch),
        Err(CheckError::NoSignature)
    );
    // A failing read.
    let (mut sim, c) = card_with_mbr(Model::Sdhc);
    sim.fail_once.push((18, Error::DataCrc));
    assert!(matches!(
        io::self_check(&mut sim, &c, &mut scratch),
        Err(CheckError::Read(e)) if e.error == Error::DataCrc
    ));
    assert_eq!(
        io::self_check(&mut sim, &c, &mut scratch[..100]),
        Err(CheckError::Scratch)
    );
}

// ---- MBR and grow --------------------------------------------------------------------------

fn put_entry(s0: &mut [u8], i: usize, status: u8, ty: u8, start: u32, len: u32) {
    let e = 446 + 16 * i;
    s0[e] = status;
    s0[e + 1..e + 4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    s0[e + 4] = ty;
    s0[e + 5..e + 8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    s0[e + 8..e + 12].copy_from_slice(&start.to_le_bytes());
    s0[e + 12..e + 16].copy_from_slice(&len.to_le_bytes());
}

/// A RustPi BPI-M5 image's sector 0: 440 bytes of boot code, disk signature, FAT32 at 8192
/// (128 MiB, bootable), data 0xDA after it (`data_len` blocks).
fn image_mbr(data_len: u32) -> [u8; 512] {
    let mut s0 = [0u8; 512];
    s0[..440].copy_from_slice(&pattern(440, 0x5A));
    s0[440..444].copy_from_slice(b"RPM5");
    put_entry(&mut s0, 0, 0x80, 0x0C, 8192, 262144);
    put_entry(&mut s0, 1, 0, mbr::VIBE_DATA, 8192 + 262144, data_len);
    s0[510] = 0x55;
    s0[511] = 0xAA;
    s0
}

#[test]
fn mbr_entries_and_the_writable_rule() {
    let s0 = image_mbr(2048);
    let used: Vec<_> = mbr::used(&s0).collect();
    assert_eq!(used.len(), 2);
    assert_eq!(
        (used[0].ty, used[0].start, used[0].len),
        (0x0C, 8192, 262144)
    );
    assert_eq!(mbr::type_name(used[0].ty), "FAT32");
    assert_eq!(mbr::type_name(used[1].ty), "vibeOS data");
    let blocks = 8 << 21; // 8 GiB card
    assert!(!mbr::writable(&s0, &used[0], blocks));
    assert!(mbr::writable(&s0, &used[1], blocks));
    // Past the card's end, at sector 0, overlapping, odd status: not writable.
    assert!(!mbr::writable(&s0, &used[1], 8192 + 262144 + 2047));
    let mut bad = s0;
    put_entry(&mut bad, 1, 0, 0xDA, 0, 100);
    assert!(!mbr::writable(&bad, &mbr::entry(&bad, 1), blocks));
    let mut bad = s0;
    put_entry(&mut bad, 1, 0, 0xDA, 200_000, 100_000);
    assert!(!mbr::writable(&bad, &mbr::entry(&bad, 1), blocks));
    let mut bad = s0;
    put_entry(&mut bad, 1, 0x12, 0xDA, 8192 + 262144, 2048);
    assert!(!mbr::writable(&bad, &mbr::entry(&bad, 1), blocks));
    // An Armbian card: one Linux partition, nothing writable, nothing to grow.
    let mut arm = [0u8; 512];
    put_entry(&mut arm, 0, 0, 0x83, 8192, 3_000_000);
    arm[510] = 0x55;
    arm[511] = 0xAA;
    assert!(!mbr::used(&arm).any(|e| mbr::writable(&arm, &e, blocks)));
    assert_eq!(mbr::plan_grow(&arm, blocks), None);
}

#[test]
fn grow_plan_conditions() {
    let blocks = 15_523_840u64; // an "8 GB" card
    let s0 = image_mbr(2048);
    let g = mbr::plan_grow(&s0, blocks).unwrap();
    assert_eq!((g.index, g.start, g.old_len), (1, 270_336, 2048));
    assert_eq!(g.new_len, blocks - 270_336);
    // Not the last partition.
    let mut s = s0;
    put_entry(&mut s, 2, 0, 0x0C, 400_000, 1000);
    assert_eq!(mbr::plan_grow(&s, blocks), None);
    // Not 0xDA.
    let mut s = s0;
    s[446 + 16 + 4] = 0x83;
    assert_eq!(mbr::plan_grow(&s, blocks), None);
    // Already filling the card (less than 1 MiB to gain).
    assert_eq!(mbr::plan_grow(&s0, 270_336 + 2048 + 2047), None);
    assert!(mbr::plan_grow(&s0, 270_336 + 2048 + 2048).is_some());
    // Ends beyond the card.
    assert_eq!(mbr::plan_grow(&s0, 270_336 + 1000), None);
    // No signature.
    let mut s = s0;
    s[510] = 0;
    assert_eq!(mbr::plan_grow(&s, blocks), None);
    // Capped at 2 TiB.
    let g = mbr::plan_grow(&s0, 1 << 33).unwrap();
    assert_eq!(g.new_len, u32::MAX as u64);
    // The grown sector: only the size field differs (CHS end already fe ff ff).
    let g = mbr::plan_grow(&s0, blocks).unwrap();
    let n = mbr::grown(&s0, &g);
    let diff: Vec<usize> = (0..512).filter(|&i| n[i] != s0[i]).collect();
    assert!(
        diff.iter()
            .all(|&i| (446 + 16 + 12..446 + 16 + 16).contains(&i)),
        "{diff:?}"
    );
    assert_eq!(mbr::entry(&n, 1).len, blocks - 270_336);
    assert_eq!(n[..446], s0[..446]);
    // An entry with zero CHS (QEMU's Pi card) also gets "beyond CHS" as its end.
    let mut z = s0;
    z[446 + 16 + 5..446 + 16 + 8].fill(0);
    let n = mbr::grown(&z, &g);
    assert_eq!(n[446 + 16 + 5..446 + 16 + 8], [0xFE, 0xFF, 0xFF]);
}

fn grow_card() -> (Sim, crate::Card) {
    let mut sim = Sim::new(Model::Sdhc, 300_032);
    sim.mem[..512].copy_from_slice(&image_mbr(4096));
    let c = init(&mut sim, &M5_SD).unwrap();
    (sim, c)
}

#[test]
fn grow_on_a_card() {
    let mut scratch = vec![0u8; 17 * 512];
    let (mut sim, c) = grow_card();
    let mut s0 = [0u8; 512];
    s0.copy_from_slice(&sim.mem[..512]);
    let before = s0;
    let r = io::grow_data_partition(&mut sim, &c, &mut s0, &mut scratch);
    let Grown::Done(g) = r else { panic!("{r:?}") };
    assert_eq!((g.old_len, g.new_len), (4096, 300_032 - 270_336));
    assert_eq!(&sim.mem[..512], &s0[..]);
    assert_eq!(s0[..446], before[..446]);
    // Exactly one block written, at 0, and read back.
    let writes: Vec<_> = sim
        .data_cmds
        .iter()
        .filter(|d| d.0 == 24 || d.0 == 25)
        .collect();
    assert_eq!(writes, [&(24, 0, 1)]);
    // Second boot: nothing to do.
    assert_eq!(
        io::grow_data_partition(&mut sim, &c, &mut s0, &mut scratch),
        Grown::NotNeeded
    );
    // A partition already used: never touched.
    let (mut sim, c) = grow_card();
    sim.mem[270_336 * 512 + 4000] = 1;
    let mut s0 = [0u8; 512];
    s0.copy_from_slice(&sim.mem[..512]);
    assert_eq!(
        io::grow_data_partition(&mut sim, &c, &mut s0, &mut scratch),
        Grown::NotBlank
    );
    assert!(!sim.data_cmds.iter().any(|d| d.0 == 24 || d.0 == 25));
    // A write the card drops: caught by the read-back.
    let (mut sim, c) = grow_card();
    sim.drop_lba0_writes = true;
    let mut s0 = [0u8; 512];
    s0.copy_from_slice(&sim.mem[..512]);
    let keep = s0;
    assert_eq!(
        io::grow_data_partition(&mut sim, &c, &mut s0, &mut scratch),
        Grown::VerifyFailed
    );
    assert_eq!(s0, keep);
    // A failing write.
    let (mut sim, c) = grow_card();
    sim.fail_once.push((24, Error::DataCrc));
    let mut s0 = [0u8; 512];
    s0.copy_from_slice(&sim.mem[..512]);
    assert!(matches!(
        io::grow_data_partition(&mut sim, &c, &mut s0, &mut scratch),
        Grown::WriteFailed(e) if e.error == Error::DataCrc
    ));
}

// ---- Registers -----------------------------------------------------------------------------

#[test]
fn csd_cid_scr_ext_csd_decoding() {
    // CSD 2.0: C_SIZE 15159 -> 7.4 GiB.
    let mut csd = [0u32; 4];
    set_bits(&mut csd, 127, 126, 1);
    set_bits(&mut csd, 69, 48, 15159);
    set_bits(&mut csd, 103, 96, 0x5A);
    assert_eq!(card::sd_csd_blocks(&csd), Some(15160 * 1024));
    assert_eq!(card::csd_tran_speed(&csd), 50_000_000);
    // CSD 1.0: C_SIZE 4095, C_SIZE_MULT 7, READ_BL_LEN 10 -> 2 GiB.
    let mut v1 = [0u32; 4];
    set_bits(&mut v1, 73, 62, 4095);
    set_bits(&mut v1, 49, 47, 7);
    set_bits(&mut v1, 83, 80, 10);
    assert_eq!(card::sd_csd_blocks(&v1), Some(4096 * 512 * 2));
    // SDUC (structure 2) is not supported.
    let mut v3 = [0u32; 4];
    set_bits(&mut v3, 127, 126, 2);
    assert_eq!(card::sd_csd_blocks(&v3), None);
    // TRAN_SPEED 0x32 = 2.5 * 10 MHz.
    set_bits(&mut v1, 103, 96, 0x32);
    assert_eq!(card::csd_tran_speed(&v1), 25_000_000);
    // SCR: structure must be 0.
    assert_eq!(Scr::parse(&[0x12, 0, 0, 0, 0, 0, 0, 0]), None);
    let s = Scr::parse(&[0x01, 0x01, 0, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!((s.version(), s.four_bit(), s.cmd23), ("1.10", false, false));
    // EXT_CSD.
    let mut e = [0u8; 512];
    e[212..216].copy_from_slice(&30_535_680u32.to_le_bytes());
    e[196] = 0x57;
    e[192] = 8;
    e[179] = 0x48;
    let x = ExtCsd::parse(&e).unwrap();
    assert_eq!(
        (x.sectors, x.hs52(), x.hs26(), x.partition_access()),
        (30_535_680, true, true, 0)
    );
    assert_eq!(ExtCsd::parse(&e[..511]), None);
    let mut f = e;
    f[185] = 1; // a volatile field: still the same device
    assert!(ExtCsd::same_device(&e, &f));
    f[213] ^= 1;
    assert!(!ExtCsd::same_device(&e, &f));
    // A CID with unprintable bytes stays one line of ASCII.
    let mut cid = [0u32; 4];
    set_bits(&mut cid, 103, 96, 0x0A);
    let s = std::format!("{}", Cid::sd(&cid));
    assert!(s.is_ascii() && !s.contains('\n'), "{s}");
}

#[test]
fn r1_and_ocr_constants() {
    assert_eq!(r1::DATA_ERRORS, 0xE438_0000);
    assert_eq!(r1::state(0x0000_0900), r1::TRAN);
    assert_eq!(r1::state_name(r1::PRG), "prg");
    assert_eq!(card::OCR_VDD_27_36, 0b1_1111_1111 << 15);
}

/// B.4's CMD_CFG table, word for word.
#[test]
fn meson_cmd_cfg_words_match_the_fact_sheet() {
    use Resp::*;
    let c = |i, r| Command::new(i, 0, r);
    type Row = (Command, Option<(u32, bool)>, u32);
    let table: &[Row] = &[
        (c(0, None), Option::None, 0x8001_A800),
        (c(8, R7), Option::None, 0x8800_A800),
        (c(55, R1), Option::None, 0xB700_A800),
        (c(41, R3), Option::None, 0xA910_A800),
        (c(1, R3), Option::None, 0x8110_A800),
        (c(2, R2), Option::None, 0x8220_A800),
        (c(9, R2), Option::None, 0x8920_A800),
        (c(3, R6), Option::None, 0x8300_A800),
        (c(3, R1), Option::None, 0x8300_A800),
        (c(7, R1b), Option::None, 0x8700_AC00),
        (c(13, R1), Option::None, 0x8D00_A800),
        (c(6, R1), Option::None, 0x8600_A800),
        (c(6, R1), Some((1, false)), 0x8604_CA01),
        (c(51, R1), Some((1, false)), 0xB304_CA01),
        (c(6, R1b), Option::None, 0x8600_AC00),
        (c(8, R1), Some((1, false)), 0x8804_CA01),
        (c(16, R1), Option::None, 0x9000_A800),
        (c(17, R1), Some((1, false)), 0x9104_CA01),
        (c(18, R1), Some((128, false)), 0x9204_CA00 + 128),
        (c(18, R1), Some((511, false)), 0x9204_CA00 + 511),
        (c(12, R1b), Option::None, 0x8C00_AC00),
        (c(24, R1), Some((1, true)), 0x980C_CA01),
        (c(25, R1), Some((7, true)), 0x990C_CA00 + 7),
        (c(23, R1), Option::None, 0x9700_A800),
    ];
    for (cmd, data, want) in table {
        assert_eq!(
            meson::cmd_cfg(cmd, *data),
            *want,
            "CMD{} {:?}",
            cmd.index,
            data
        );
    }
    assert_eq!(meson::cmd_cfg(&Command::STOP, Option::None), 0x8C00_AC00);
}

/// B.3's CLOCK table, both styles, and the rates.
#[test]
fn meson_clock_words_match_the_fact_sheet() {
    let rows: &[(u32, u32, u32, u32)] = &[
        // target, Linux word, U-Boot SM1 word, actual Hz
        (400_000, 0x1000_023C, 0x0000_033C, 400_000),
        (25_000_000, 0x1000_0268, 0x0000_0368, 25_000_000),
        (35_000_000, 0x1000_025D, 0x0000_035D, 34_482_758),
        (40_000_000, 0x1000_0259, 0x0000_0359, 40_000_000),
        (50_000_000, 0x1000_0254, 0x0000_0354, 50_000_000),
        // eMMC HS52: 52 MHz is not reachable from 1 GHz without exceeding it; 50.
        (52_000_000, 0x1000_0254, 0x0000_0354, 50_000_000),
    ];
    for &(t, linux, uboot, hz) in rows {
        let l = meson::clock(t, Style::Linux).unwrap();
        assert_eq!((l.word, l.hz), (linux, hz), "{t}");
        assert!(l.hz <= t);
        assert_eq!(meson::clock(t, Style::UBootSm1).unwrap().word, uboot, "{t}");
    }
    // U-Boot's f_min, 381 kHz: divisor 63 of 24 MHz.
    let m = meson::clock(380_953, Style::UBootSm1).unwrap();
    assert_eq!((m.word, m.div, m.src), (0x0000_033F, 63, 0));
    assert_eq!(meson::clock(300_000, Style::Linux), None);
    // 20 MHz comes from 1 GHz / 50, 12 MHz from 24 / 2: the higher rate not above the target.
    assert_eq!(
        meson::clock(20_000_000, Style::Linux).unwrap().hz,
        20_000_000
    );
    assert_eq!(meson::clock(12_000_000, Style::Linux).unwrap().src, 0);
    // No target ever gives a faster clock or divisor 0.
    for t in (400_000..60_000_000).step_by(77_777) {
        let c = meson::clock(t, Style::Linux).unwrap();
        assert!(c.hz <= t && c.div >= 1 && c.div <= 63, "{t}");
    }
}

#[test]
fn meson_cfg_response_status_and_clk0() {
    // Linux's meson_mmc_cfg_init: 0x0800_4890 at 1 bit; widths by RMW.
    assert_eq!(meson::cfg_word(1, 9), 0x0800_4890);
    assert_eq!(meson::cfg_word(4, 9), 0x0800_4891);
    assert_eq!(meson::cfg_word(8, 9), 0x0800_4892);
    assert_eq!(meson::cfg_word(1, 3), 0x0800_4830);
    assert_eq!(meson::blk_len_log2(512), Some(9));
    assert_eq!(meson::blk_len_log2(64), Some(6));
    assert_eq!(meson::blk_len_log2(8), Some(3));
    assert_eq!(meson::blk_len_log2(1024), None);
    assert_eq!(meson::blk_len_log2(500), None);
    // Responses: 48 bits in RSP0; 136 bits RSP3 = 127..96, no shift.
    let rsp = [0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444];
    assert_eq!(meson::response(rsp, Resp::R1), [0x1111_1111, 0, 0, 0]);
    assert_eq!(meson::response(rsp, Resp::R2), rsp);
    assert_eq!(meson::response(rsp, Resp::None), [0; 4]);
    // STATUS meanings.
    let c = Command::new(17, 0, Resp::R1);
    let r3 = Command::new(41, 0, Resp::R3);
    let busy = Command::new(7, 0, Resp::R1b);
    assert_eq!(meson::status_error(0x2000, &c, true), Option::None);
    assert_eq!(
        meson::status_error(0x2800, &c, true),
        Some(Error::NoResponse)
    );
    assert_eq!(
        meson::status_error(0x2400, &c, true),
        Some(Error::ResponseCrc)
    );
    // R3 has no CRC: a CRC flag is not an error.
    assert_eq!(meson::status_error(0x2400, &r3, false), Option::None);
    assert_eq!(meson::status_error(0x2004, &c, true), Some(Error::DataCrc));
    assert_eq!(meson::status_error(0x2100, &c, true), Some(Error::DataCrc));
    assert_eq!(
        meson::status_error(0x1000, &c, true),
        Some(Error::DataTimeout)
    );
    assert_eq!(meson::status_error(0x1000, &busy, false), Some(Error::Busy));
    assert_eq!(
        meson::status_error(0x0200, &c, true),
        Some(Error::Controller(0x200))
    );
    assert_eq!(meson::status_error(0, &c, true), Some(Error::Controller(0)));
    assert_eq!(
        std::format!("{}", meson::StatusBits(0x8001_2800)),
        "0x80012800 (RESP_TIMEOUT END_OF_CHAIN BUSY DAT0=1)"
    );
    assert_eq!(
        std::format!("{}", meson::StatusBits(0x0000_2003)),
        "0x00002003 (RXD_CRC lines 0x03 END_OF_CHAIN DAT0=0)"
    );
    // HHI clk0: the fact sheet's "mux 0, divider 0, gate 1" for each controller.
    let b = meson::CLK0_B;
    assert_eq!(b.at_24mhz(0xFFFF_FFFF), 0xF180_FFFF);
    assert_eq!(b.at_24mhz(0), 1 << 23);
    assert!(b.is_24mhz(0x0080_0000) && !b.is_24mhz(0x0280_0000) && !b.is_24mhz(0));
    assert_eq!(b.rate(0x0080_0000), Some(24_000_000));
    assert_eq!(b.rate(0x0280_0000 | 1 << 16), Some(500_000_000));
    assert_eq!(b.rate(0), Option::None);
    let c = meson::CLK0_C;
    assert_eq!(c.at_24mhz(0xFFFF_FFFF), 0xFFFF_F180);
    assert!(c.is_24mhz(0x80));
    // The SD and SDIO fields share 0x264: the SDIO half is kept.
    assert_eq!(b.at_24mhz(0x0000_0A85), 0x0080_0A85);
}

#[test]
fn poll_spins_briefly_then_sleeps() {
    let mut sim = Sim::new(Model::Sdhc, 2048);
    let mut n = 0;
    let r = crate::cmd::poll(&mut sim, 5000, 1000, |s| {
        n += 1;
        s.now += 10;
        None::<()>
    });
    assert!(r.is_none());
    // 20 back-to-back tries in the first 200 us, then one per millisecond.
    assert!((25..=30).contains(&n), "{n}");
}

#[test]
fn hostile_answers_never_panic() {
    // Every 136-bit pattern through the decoders.
    for seed in 0..2000u32 {
        let r = [
            seed.wrapping_mul(0x9E37_79B9),
            seed.wrapping_mul(0x85EB_CA6B),
            seed.wrapping_mul(0xC2B2_AE35),
            seed ^ 0xFFFF_0000,
        ];
        let _ = card::sd_csd_blocks(&r);
        let _ = card::csd_v1_blocks(&r);
        let _ = card::csd_tran_speed(&r);
        let _ = std::format!("{}{}", Cid::sd(&r), Cid::mmc(&r));
        let b = r[0].to_le_bytes();
        let _ = Scr::parse(&[b[0], b[1], b[2], b[3], 0, 0, 0, 0]);
        let mut s0 = [0u8; 512];
        for (i, x) in s0.iter_mut().enumerate() {
            *x = (seed.wrapping_mul(i as u32 + 1) >> 7) as u8;
        }
        s0[510] = 0x55;
        s0[511] = 0xAA;
        for e in mbr::used(&s0) {
            let _ = mbr::writable(&s0, &e, u64::MAX);
        }
        let _ = mbr::plan_grow(&s0, u64::MAX);
        let _ = mbr::plan_grow(&s0, 0);
    }
}
