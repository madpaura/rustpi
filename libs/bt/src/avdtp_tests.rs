//! AVDTP: our source endpoint against a sink that configures it, and our own procedure.

use alloc::vec;
use alloc::vec::Vec;

use crate::avdtp::{self, Event, SbcCaps, Source, State};

/// A command from the peer: label, single packet, command.
fn cmd(label: u8, signal: u8, d: &[u8]) -> Vec<u8> {
    let mut v = vec![label << 4, signal];
    v.extend_from_slice(d);
    v
}

/// The peer's accept of our command with `label`.
fn accept(label: u8, signal: u8, d: &[u8]) -> Vec<u8> {
    let mut v = vec![label << 4 | 2, signal];
    v.extend_from_slice(d);
    v
}

fn run(s: &mut Source, p: &[u8]) -> (Vec<Vec<u8>>, Vec<Event>) {
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    s.handle(p, &mut out, &mut ev);
    (out, ev)
}

const CONFIG: SbcCaps = SbcCaps {
    freq: 0x20,
    mode: 0x01,
    blocks: 0x10,
    subbands: 0x04,
    alloc: 0x01,
    min_bitpool: 2,
    max_bitpool: 53,
};

#[test]
fn a_sink_configures_and_starts_us() {
    let mut s = Source::new(true);
    let (out, _) = run(&mut s, &cmd(1, avdtp::DISCOVER, &[]));
    // Accept: our SEID 1, not in use, audio source.
    assert_eq!(out, vec![vec![0x12, avdtp::DISCOVER, 1 << 2, 0x00]]);
    let (out, _) = run(&mut s, &cmd(2, avdtp::GET_ALL_CAPABILITIES, &[1 << 2]));
    assert_eq!(avdtp::sbc_in(&out[0][2..]), Some(SbcCaps::OURS));
    assert!(avdtp::categories(&out[0][2..]).any(|(c, _)| c == avdtp::CAT_DELAY_REPORTING));
    let (out, _) = run(&mut s, &cmd(2, avdtp::GET_CAPABILITIES, &[1 << 2]));
    assert!(!avdtp::categories(&out[0][2..]).any(|(c, _)| c == avdtp::CAT_DELAY_REPORTING));
    // Set Configuration: ACP 1, INT 3, transport + SBC 44.1 joint 16/8 loudness 2..53.
    let mut d = vec![1 << 2, 3 << 2, 1, 0, 7, 6, 0, 0];
    d.extend_from_slice(&CONFIG.bytes());
    let (out, ev) = run(&mut s, &cmd(3, avdtp::SET_CONFIGURATION, &d));
    assert_eq!(out, vec![vec![0x32, avdtp::SET_CONFIGURATION]]);
    assert_eq!(ev, vec![Event::Configured(CONFIG)]);
    assert_eq!((s.state, s.peer_seid), (State::Configured, 3));
    assert_eq!(CONFIG.numbers(), (44_100, 2, 16, 8, false, 53));
    // A2DP's high quality: 119-byte frames (as vibe-sbc's).
    assert_eq!(CONFIG.frame_len(), 119);
    assert_eq!(SbcCaps { mode: 0x08, max_bitpool: 31, ..CONFIG }.frame_len(), 70);
    let (_, ev) = run(&mut s, &cmd(4, avdtp::OPEN, &[1 << 2]));
    assert_eq!(ev, vec![Event::Opened { we_connect: false }]);
    let (_, ev) = run(&mut s, &cmd(5, avdtp::START, &[1 << 2]));
    assert_eq!((ev, s.state), (vec![Event::Started], State::Streaming));
    let (_, ev) = run(&mut s, &cmd(6, avdtp::DELAY_REPORT, &[1 << 2, 0x05, 0xdc]));
    assert_eq!(ev, vec![Event::Delay(1500)]);
    let (_, ev) = run(&mut s, &cmd(7, avdtp::SUSPEND, &[1 << 2]));
    assert_eq!((ev, s.state), (vec![Event::Suspended], State::Open));
    let (out, ev) = run(&mut s, &cmd(8, avdtp::CLOSE, &[1 << 2]));
    assert_eq!(out, vec![vec![0x82, avdtp::CLOSE]]);
    assert_eq!((ev, s.state), (vec![Event::Closed], State::Idle));
}

#[test]
fn bad_requests_are_refused() {
    let mut s = Source::new(false);
    // Another endpoint.
    let (out, _) = run(&mut s, &cmd(1, avdtp::GET_CAPABILITIES, &[5 << 2]));
    assert_eq!(out, vec![vec![0x13, avdtp::GET_CAPABILITIES, avdtp::ERR_BAD_ACP_SEID]]);
    // Two sampling frequencies in a configuration.
    let mut d = vec![1 << 2, 3 << 2, 1, 0, 7, 6, 0, 0];
    d.extend_from_slice(&SbcCaps { freq: 0x30, ..CONFIG }.bytes());
    let (out, ev) = run(&mut s, &cmd(2, avdtp::SET_CONFIGURATION, &d));
    assert_eq!(out, vec![vec![0x23, avdtp::SET_CONFIGURATION, avdtp::CAT_MEDIA_CODEC, avdtp::ERR_UNSUPPORTED_CONFIGURATION]]);
    assert!(ev.is_empty());
    // Content protection: not ours.
    let mut d = vec![1 << 2, 3 << 2, 4, 2, 2, 0, 7, 6, 0, 0];
    d.extend_from_slice(&CONFIG.bytes());
    let (out, _) = run(&mut s, &cmd(3, avdtp::SET_CONFIGURATION, &d));
    assert_eq!(out[0][2..], [avdtp::CAT_CONTENT_PROTECTION, avdtp::ERR_BAD_SERV_CATEGORY]);
    // Start before open; an unknown signal.
    let (out, _) = run(&mut s, &cmd(4, avdtp::START, &[1 << 2]));
    assert_eq!(out[0][3], avdtp::ERR_BAD_STATE);
    let (out, _) = run(&mut s, &cmd(5, 0x3f, &[]));
    assert_eq!(out, vec![vec![0x51, 0x3f]]);
}

#[test]
fn we_discover_configure_and_open() {
    let mut s = Source::new(true);
    let d = s.connect().unwrap();
    assert_eq!(d, vec![0x10, avdtp::DISCOVER]);
    assert!(s.connect().is_none());
    // A source endpoint (2) and a sink (4), both free.
    let (out, ev) = run(&mut s, &accept(1, avdtp::DISCOVER, &[2 << 2, 0x00, 4 << 2, 0x08]));
    assert!(ev.is_empty());
    assert_eq!(out, vec![vec![0x20, avdtp::GET_ALL_CAPABILITIES, 4 << 2]]);
    // The sink: SBC 44.1/48, every mode and size, bitpool 2..35, delay reporting.
    let caps = [1, 0, 7, 6, 0, 0, 0x33, 0xff, 2, 35, 8, 0];
    let (out, ev) = run(&mut s, &accept(2, avdtp::GET_ALL_CAPABILITIES, &caps));
    assert!(ev.is_empty());
    let chosen = SbcCaps { max_bitpool: 35, ..CONFIG };
    let mut want = vec![0x30, avdtp::SET_CONFIGURATION, 4 << 2, 1 << 2, 1, 0, 7, 6, 0, 0];
    want.extend_from_slice(&chosen.bytes());
    want.extend_from_slice(&[8, 0]);
    assert_eq!(out, vec![want]);
    let (out, ev) = run(&mut s, &accept(3, avdtp::SET_CONFIGURATION, &[]));
    assert_eq!(ev, vec![Event::Configured(chosen)]);
    assert_eq!(out, vec![vec![0x40, avdtp::OPEN, 4 << 2]]);
    let (_, ev) = run(&mut s, &accept(4, avdtp::OPEN, &[]));
    assert_eq!(ev, vec![Event::Opened { we_connect: true }]);
    let st = s.start().unwrap();
    assert_eq!(st, vec![0x50, avdtp::START, 4 << 2]);
    let (_, ev) = run(&mut s, &accept(5, avdtp::START, &[]));
    assert_eq!((ev, s.state), (vec![Event::Started], State::Streaming));
    // An answer with a stale label is ignored.
    let (_, ev) = run(&mut s, &accept(9, avdtp::START, &[]));
    assert!(ev.is_empty());
}

#[test]
fn no_usable_sink() {
    let mut s = Source::new(false);
    s.connect();
    let (out, _) = run(&mut s, &accept(1, avdtp::DISCOVER, &[3 << 2, 0x08]));
    assert_eq!(out[0][1], avdtp::GET_CAPABILITIES);
    // AAC only.
    let (_, ev) = run(&mut s, &accept(2, avdtp::GET_CAPABILITIES, &[7, 8, 0, 2, 0x80, 1, 2, 3, 4, 5]));
    assert_eq!(ev, vec![Event::Failed("no audio sink that takes SBC")]);
}

#[test]
fn choosing_a_configuration() {
    // A mono 48 kHz-only sink with a small bitpool.
    let sink = SbcCaps { freq: 0x10, mode: 0x08, blocks: 0x30, subbands: 0x0c, alloc: 0x02, min_bitpool: 10, max_bitpool: 30 };
    let c = sink.choose().unwrap();
    assert_eq!(c, SbcCaps { freq: 0x10, mode: 0x08, blocks: 0x10, subbands: 0x04, alloc: 0x02, min_bitpool: 10, max_bitpool: 30 });
    assert!(c.is_config_we_take());
    assert_eq!(c.numbers(), (48_000, 1, 16, 8, true, 30));
    assert!(SbcCaps { min_bitpool: 60, max_bitpool: 70, ..sink }.choose().is_none());
    assert!(SbcCaps { freq: 0, ..sink }.choose().is_none());
}

#[test]
fn media_packets() {
    let mut out = Vec::new();
    avdtp::media_packet(0x1234, 0x0001_0203, 7, &[0x9c, 1, 2], &mut out);
    assert_eq!(out, vec![0x80, 0x60, 0x12, 0x34, 0, 1, 2, 3, 0, 0, 0, 1, 7, 0x9c, 1, 2]);
    assert_eq!(avdtp::MEDIA_HEADER, 13);
}

#[test]
fn avdtp_survives_garbage() {
    let mut x = 0xdead_beef_cafe_f00du64;
    for _ in 0..30_000 {
        let mut s = Source::new(x & 1 == 0);
        if x & 2 == 0 {
            s.connect();
        }
        for _ in 0..6 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 24) as usize;
            let mut p: Vec<u8> = (0..n).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            if p.len() >= 2 {
                p[0] &= 0xf3; // single packets mostly
                p[1] %= 0x0e;
                if p.len() >= 3 {
                    p[2] = if x & 4 == 0 { 1 << 2 } else { p[2] };
                }
            }
            let (mut out, mut ev) = (Vec::new(), Vec::new());
            s.handle(&p, &mut out, &mut ev);
        }
    }
}
