//! A scripted client walks a session through the connection sequence; input, updates,
//! channels and the planar codec are checked on their own. (Real clients are the integration
//! test: FreeRDP against `/bin/rdpd`.)

extern crate std;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::connect::{self, CLIENT_USER, IO_CHANNEL, MCS_BASE};
use crate::input::{Button, Input};
use crate::session::{Event, Session};
use crate::update::{Frame, Rect};
use crate::wire::{self, Put};
use crate::{planar, share};

// ---- what a client sends (built from MS-RDPBCGR's structures) --------------------------------

fn tpkt(x224: &[u8]) -> Vec<u8> {
    let mut v = vec![3, 0];
    v.u16_be((4 + x224.len()) as u16);
    v.extend_from_slice(x224);
    v
}

fn connection_request(protocols: u32) -> Vec<u8> {
    let mut x = vec![0, 0xe0, 0, 0, 0, 0, 0];
    x.extend_from_slice(b"Cookie: mstshash=tester\r\n");
    x.extend_from_slice(&[0x01, 0x00, 8, 0]);
    x.u32(protocols);
    x[0] = (x.len() - 1) as u8;
    tpkt(&x)
}

fn ber(tag: &[u8], body: &[u8]) -> Vec<u8> {
    let mut v = tag.to_vec();
    if body.len() < 0x80 {
        v.push(body.len() as u8);
    } else {
        v.push(0x82);
        v.u16_be(body.len() as u16);
    }
    v.extend_from_slice(body);
    v
}

fn client_blocks(channels: &[&str]) -> Vec<u8> {
    let mut core = Vec::new();
    core.u32(0x0008_0004);
    core.u16(1920);
    core.u16(1080);
    core.u16(0xca01);
    core.u16(0xaa03);
    core.u32(0x0409);
    core.u32(2600);
    let mut name = wire::to_utf16le("TESTPC");
    name.resize(32, 0);
    core.extend_from_slice(&name);
    core.u32(4);
    core.u32(0);
    core.u32(12);
    core.extend_from_slice(&[0u8; 64]);
    core.u16(0xca01);
    core.u16(1);
    core.u32(0);
    core.u16(24); // highColorDepth
    core.u16(0x000f); // supportedColorDepths (32 bpp included)
    core.u16(0x0001);
    core.extend_from_slice(&[0u8; 64]);
    core.push(0x07);
    core.push(0);
    core.u32(connect::PROTOCOL_SSL);
    let mut b = Vec::new();
    b.u16(0xc001);
    b.u16((4 + core.len()) as u16);
    b.extend_from_slice(&core);
    b.u16(0xc002);
    b.u16(12);
    b.u32(0);
    b.u32(0);
    b.u16(0xc003);
    b.u16((8 + 12 * channels.len()) as u16);
    b.u32(channels.len() as u32);
    for c in channels {
        let mut n = [0u8; 8];
        n[..c.len()].copy_from_slice(c.as_bytes());
        b.extend_from_slice(&n);
        b.u32(0x8080_0000);
    }
    b
}

fn mcs_connect_initial(channels: &[&str]) -> Vec<u8> {
    let blocks = client_blocks(channels);
    let mut gcc = vec![0x00, 0x05, 0x00, 0x14, 0x7c, 0x00, 0x01];
    let mut ccr = vec![0x00, 0x08, 0x00, 0x10, 0x00, 0x01, 0xc0, 0x00];
    ccr.extend_from_slice(b"Duca");
    ccr.push(0x80 | (blocks.len() >> 8) as u8);
    ccr.push(blocks.len() as u8);
    ccr.extend_from_slice(&blocks);
    gcc.push(0x80 | (ccr.len() >> 8) as u8);
    gcc.push(ccr.len() as u8);
    gcc.extend_from_slice(&ccr);
    let params = {
        let mut p = Vec::new();
        for v in [34u8, 2, 0, 1, 0, 1, 0xff, 2] {
            p.extend(ber(&[0x02], &[v]));
        }
        p
    };
    let mut body = Vec::new();
    body.extend(ber(&[0x04], &[1]));
    body.extend(ber(&[0x04], &[1]));
    body.extend(ber(&[0x01], &[0xff]));
    for _ in 0..3 {
        body.extend(ber(&[0x30], &params));
    }
    body.extend(ber(&[0x04], &gcc));
    let mcs = ber(&[0x7f, 0x65], &body);
    wire::x224_data(&mcs)
}

fn send_data(channel: u16, data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x64];
    v.u16_be(CLIENT_USER - MCS_BASE);
    v.u16_be(channel);
    v.push(0x70);
    v.push(0x80 | (data.len() >> 8) as u8);
    v.push(data.len() as u8);
    v.extend_from_slice(data);
    wire::x224_data(&v)
}

fn client_info(user: &str, password: &str) -> Vec<u8> {
    let mut v = Vec::new();
    v.u16(connect::SEC_INFO_PKT);
    v.u16(0);
    v.u32(0);
    v.u32(0x10 | 0x08 | 0x01); // unicode, autologon, mouse
    let (d, u, p) = (wire::to_utf16le(""), wire::to_utf16le(user), wire::to_utf16le(password));
    for s in [&d, &u, &p] {
        v.u16((s.len() - 2) as u16);
    }
    v.u16(0);
    v.u16(0);
    v.extend_from_slice(&d);
    v.extend_from_slice(&u);
    v.extend_from_slice(&p);
    v.extend_from_slice(&[0, 0, 0, 0]);
    v
}

/// A client share data PDU of type `t2`.
fn share_data(t2: u8, body: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    d.u32(share::SHARE_ID);
    d.push(0);
    d.push(1);
    d.u16((4 + body.len()) as u16);
    d.push(t2);
    d.push(0);
    d.u16(0);
    d.extend_from_slice(body);
    let mut c = Vec::new();
    c.u16((6 + d.len()) as u16);
    c.u16(0x17);
    c.u16(CLIENT_USER);
    c.extend_from_slice(&d);
    c
}

fn confirm_active() -> Vec<u8> {
    let mut caps = Vec::new();
    let mut cap = |t: u16, b: &[u8]| {
        caps.u16(t);
        caps.u16((4 + b.len()) as u16);
        caps.extend_from_slice(b);
    };
    // General: fast-path output in extraFlags.
    let mut g = vec![0u8; 10];
    g.u16(0x0001);
    g.extend_from_slice(&[0u8; 8]);
    cap(1, &g);
    let mut b = Vec::new();
    for v in [32u16, 1, 1, 1, 1920, 1080, 0, 1, 1] {
        b.u16(v);
    }
    b.extend_from_slice(&[0, 0, 1, 0, 0, 0]);
    cap(2, &b);
    cap(8, &[1, 0, 25, 0, 25, 0]);
    // Order: as FreeRDP fills it, the screen-to-screen copy among others.
    let mut o = vec![0u8; 20];
    for v in [1u16, 20, 0, 1, 0, 0x002a] {
        o.u16(v);
    }
    let mut support = [0u8; 32];
    for i in [0, 1, 2, 8, 9, 10, 11] {
        support[i] = 1;
    }
    o.extend_from_slice(&support);
    o.extend_from_slice(&[0u8; 20]);
    cap(3, &o);
    let mut m = Vec::new();
    m.u32(0x0040_0000);
    cap(26, &m);
    cap(27, &[1, 0]);
    let mut body = Vec::new();
    body.u32(share::SHARE_ID);
    body.u16(0x03ea);
    body.u16(6);
    body.u16((caps.len() + 4) as u16);
    body.extend_from_slice(b"MSTSC\0");
    body.u16(6);
    body.u16(0);
    body.extend_from_slice(&caps);
    let mut c = Vec::new();
    c.u16((6 + body.len()) as u16);
    c.u16(0x13);
    c.u16(CLIENT_USER);
    c.extend_from_slice(&body);
    c
}

/// The session through to active; the events seen on the way.
fn connected(channels: &[&str]) -> (Session, Vec<Event>) {
    let mut s = Session::new(1280, 800);
    let mut ev = Vec::new();
    let feed = |s: &mut Session, b: &[u8], ev: &mut Vec<Event>| {
        s.input(b).expect("accepted");
        while let Some(e) = s.next_event() {
            ev.push(e);
        }
    };
    feed(&mut s, &connection_request(connect::PROTOCOL_SSL | connect::PROTOCOL_HYBRID), &mut ev);
    let cc = s.output();
    // X.224 Connection Confirm: TLS selected.
    assert_eq!(cc[5], 0xd0);
    assert_eq!(cc[11..], [0x02, 0x01, 8, 0, 1, 0, 0, 0]);
    assert_eq!(ev, vec![Event::StartTls]);
    feed(&mut s, &mcs_connect_initial(channels), &mut ev);
    let resp = s.output();
    let mcs = wire::x224_data_payload(&resp).unwrap();
    assert_eq!(mcs[..2], [0x7f, 0x66]);
    // The response names the I/O channel and one id per static channel.
    let at = mcs.windows(2).position(|w| w == [0x03, 0x0c]).expect("SC_NET");
    assert_eq!(u16::from_le_bytes([mcs[at + 4], mcs[at + 5]]), IO_CHANNEL);
    assert_eq!(u16::from_le_bytes([mcs[at + 6], mcs[at + 7]]) as usize, channels.len());
    feed(&mut s, &wire::x224_data(&[0x04, 0x01, 0x00, 0x01, 0x00]), &mut ev);
    feed(&mut s, &wire::x224_data(&[0x28]), &mut ev);
    assert_eq!(wire::x224_data_payload(&s.output()).unwrap(), [0x2e, 0x00, 0x00, 0x06]);
    let mut ids = vec![CLIENT_USER, IO_CHANNEL];
    ids.extend((0..channels.len()).map(|i| connect::FIRST_STATIC + i as u16));
    for id in ids {
        let mut j = vec![0x38];
        j.u16_be(CLIENT_USER - MCS_BASE);
        j.u16_be(id);
        feed(&mut s, &wire::x224_data(&j), &mut ev);
        let c = s.output();
        let p = wire::x224_data_payload(&c).unwrap();
        assert_eq!(p[..2], [0x3e, 0x00]);
        assert_eq!(u16::from_be_bytes([p[6], p[7]]), id);
    }
    feed(&mut s, &send_data(IO_CHANNEL, &client_info("vibe", "s3cret")), &mut ev);
    // Licence (valid client), then Demand Active.
    let out = s.output();
    assert!(out.windows(4).any(|w| w == [0xff, 0x03, 0x10, 0x00]));
    assert!(out.windows(4).any(|w| w == b"RDP\0"));
    feed(&mut s, &send_data(IO_CHANNEL, &confirm_active()), &mut ev);
    for p in [
        share_data(share::DATA_SYNCHRONIZE, &[1, 0, 0xea, 0x03]),
        share_data(share::DATA_CONTROL, &[4, 0, 0, 0, 0, 0, 0, 0]),
        share_data(share::DATA_CONTROL, &[1, 0, 0, 0, 0, 0, 0, 0]),
        share_data(share::DATA_FONT_LIST, &[0, 0, 0, 0, 3, 0, 0x32, 0]),
    ] {
        feed(&mut s, &send_data(IO_CHANNEL, &p), &mut ev);
    }
    let fin = s.output();
    // Synchronize, Cooperate, Granted Control, Font Map: four slow-path PDUs.
    assert!(fin.iter().filter(|&&b| b == 3).count() >= 4);
    assert!(s.is_active());
    (s, ev)
}

#[test]
fn a_client_connects() {
    let (s, ev) = connected(&["cliprdr", "rdpsnd", "drdynvc"]);
    assert_eq!(
        ev[1],
        Event::Login(connect::ClientInfo {
            domain: String::new(),
            user: "vibe".into(),
            password: "s3cret".into(),
            autologon: true,
        })
    );
    assert_eq!(ev.last(), Some(&Event::Ready));
    let c = s.client();
    assert_eq!((c.width, c.height, c.client_name.as_str()), (1920, 1080, "TESTPC"));
    assert_eq!(c.channels.len(), 3);
    assert_eq!(c.channels[0].0, "cliprdr");
}

#[test]
fn clients_that_cannot_do_tls_are_refused() {
    for protocols in [connect::PROTOCOL_HYBRID, connect::PROTOCOL_HYBRID_EX, connect::PROTOCOL_RDP] {
        let mut s = Session::new(800, 600);
        s.input(&connection_request(protocols)).unwrap();
        let cc = s.output();
        // RDP Negotiation Failure: SSL required by server.
        assert_eq!(cc[11..15], [0x03, 0, 8, 0]);
        assert!(matches!(s.next_event(), Some(Event::Closed(_))));
    }
}

#[test]
fn input_events() {
    let (mut s, _) = connected(&[]);
    // Fast path: 'A' down (scancode 0x1e), up; Up arrow (extended 0x48); a move; a left click;
    // a wheel notch down; Unicode 'é'.
    let mut ev = Vec::new();
    ev.extend_from_slice(&[0x00, 0x1e, 0x01, 0x1e, 0x02, 0x48]);
    ev.push(0x20);
    for v in [0x0800u16, 100, 200] {
        ev.u16(v);
    }
    ev.push(0x20);
    for v in [0x9000u16, 100, 200] {
        ev.u16(v);
    }
    ev.push(0x20);
    for v in [0x0200u16 | 0x0100 | 0x0088, 0, 0] {
        ev.u16(v);
    }
    ev.push(0x80);
    ev.u16(0x00e9);
    let mut pdu = vec![(7u8) << 2, 0];
    pdu.extend_from_slice(&ev);
    pdu[1] = pdu.len() as u8;
    s.input(&pdu).unwrap();
    let Some(Event::Input(v)) = s.next_event() else {
        panic!("input")
    };
    assert_eq!(
        v,
        vec![
            Input::Key { code: 30, pressed: true },
            Input::Key { code: 30, pressed: false },
            Input::Key { code: 103, pressed: true },
            Input::Move { x: 100, y: 200 },
            Input::Button { button: Button::Left, pressed: true, x: 100, y: 200 },
            Input::Wheel { vertical: -120, horizontal: 0 },
            Input::Unicode { ch: 0xe9, pressed: true },
        ]
    );
}

#[test]
fn bitmap_updates_and_pointers() {
    let (mut s, _) = connected(&[]);
    let (w, h) = (200u32, 150u32);
    let px: Vec<u32> = (0..w * h).map(|i| 0xff00_0000 | i.wrapping_mul(2654435761)).collect();
    let f = Frame { px: &px, width: w, height: h, stride: w as usize };
    s.send_bitmaps(&f, &[Rect { x: 10, y: 20, w: 150, h: 100 }]);
    let out = s.output();
    // Fast-path PDUs (header byte 0) of bitmap updates (code 1), each within the limit.
    let mut at = 0;
    let mut pdus = 0;
    while at < out.len() {
        let n = wire::pdu_length(&out[at..]).unwrap();
        assert_eq!(out[at], 0);
        assert!(n <= crate::update::MAX_PDU);
        let body = if out[at + 1] & 0x80 != 0 { at + 3 } else { at + 2 };
        assert_eq!(out[body] & 0x0f, 1);
        at += n;
        pdus += 1;
    }
    assert_eq!(at, out.len());
    assert!(pdus >= 2);
    s.send_pointer((3, 4), 32, 32, &vec![0x8000_0000; 32 * 32]);
    let p = s.output();
    assert_eq!(p[0], 0);
    let body = if p[1] & 0x80 != 0 { 3 } else { 2 };
    assert_eq!(p[body] & 0x0f, 0xb);
}

#[test]
fn tiles_cover_the_damage_exactly() {
    let t = crate::update::tiles(&[Rect { x: 50, y: 60, w: 200, h: 70 }, Rect { x: 1900, y: 0, w: 100, h: 10 }], 1920, 1080);
    let area: u32 = t.iter().map(|r| r.w * r.h).sum();
    assert_eq!(area, 200 * 70 + 20 * 10);
    assert!(t.iter().all(|r| r.w <= 64 && r.h <= 64 && r.x + r.w <= 1920));
}

#[test]
fn virtual_channels_reassemble() {
    let (mut s, _) = connected(&["cliprdr"]);
    let msg: Vec<u8> = (0..4000u32).map(|i| i as u8).collect();
    let chunks: Vec<&[u8]> = msg.chunks(1600).collect();
    for (i, c) in chunks.iter().enumerate() {
        let mut d = Vec::new();
        d.u32(msg.len() as u32);
        d.u32((i == 0) as u32 | ((i + 1 == chunks.len()) as u32) << 1);
        d.extend_from_slice(c);
        s.input(&send_data(connect::FIRST_STATIC, &d)).unwrap();
    }
    assert_eq!(s.next_event(), Some(Event::Channel { name: "cliprdr".into(), data: msg.clone() }));
    // And out: three chunks.
    assert!(s.send_channel("cliprdr", &msg));
    let out = s.output();
    let mut at = 0;
    let mut n = 0;
    while at < out.len() {
        at += wire::pdu_length(&out[at..]).unwrap();
        n += 1;
    }
    assert_eq!(n, 3);
    assert!(!s.send_channel("rdpsnd", b"x"));
}

#[test]
fn garbage_ends_the_session_cleanly() {
    let mut x = 0x1234_5678_9abc_def1u64;
    for round in 0..3000 {
        let (mut s, _) = if round % 2 == 0 {
            (Session::new(640, 480), Vec::new())
        } else {
            connected(&["cliprdr"])
        };
        for _ in 0..8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 200) as usize;
            let mut b: Vec<u8> = (0..n).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            if b.len() >= 4 && x & 1 == 0 {
                b[0] = 3;
                b[1] = 0;
                b[2] = 0;
                b[3] = b.len() as u8;
            }
            let _ = s.input(&b);
        }
    }
}

// ---- planar ---------------------------------------------------------------------------------

fn sample(w: u32, h: u32, seed: u32) -> Vec<u32> {
    // Flat areas, gradients, text-like noise and an opaque alpha: what a desktop looks like.
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let base = if (x / 16 + y / 16) % 3 == 0 { 0xffe0e4e8 } else { 0xff204060 + (x & 0x3f) };
            if (x * 7 + y * 13 + seed).is_multiple_of(97) { base ^ 0x00ff00ff } else { base }
        })
        .collect()
}

#[test]
fn planar_round_trips() {
    for (w, h) in [(64u32, 64u32), (4, 1), (1, 7), (63, 17), (200, 3)] {
        for seed in 0..5 {
            let px = sample(w, h, seed);
            let c = planar::encode(w, h, |x, y| px[(y * w + x) as usize]);
            let back = planar::decode(&c, w, h).expect("decodes");
            assert_eq!(back, px, "{w}x{h}");
        }
    }
    // Random pixels too (no runs to find).
    let mut x = 7u64;
    let px: Vec<u32> = (0..64 * 64)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u32
        })
        .collect();
    let c = planar::encode(64, 64, |a, b| px[(b * 64 + a) as usize]);
    assert_eq!(planar::decode(&c, 64, 64).unwrap(), px);
    // A desktop-like tile shrinks a lot.
    let flat = sample(64, 64, 0);
    let c = planar::encode(64, 64, |a, b| flat[(b * 64 + a) as usize]);
    assert!(c.len() < 64 * 64 * 4 / 4, "{} bytes", c.len());
}

/// FreeRDP's own planar decoder (libfreerdp3, through Python's ctypes) reads our tiles the
/// right way up, decoding them as its client decodes bitmap updates.
#[test]
#[ignore]
fn freerdp_decodes_our_planar_tiles() {
    let dir = std::env::temp_dir().join(std::format!("vibe-rdp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("planar.py");
    std::fs::write(
        &script,
        r#"
import ctypes, sys
lib = ctypes.CDLL("libfreerdp3.so.3")
lib.freerdp_bitmap_planar_context_new.restype = ctypes.c_void_p
lib.freerdp_bitmap_planar_context_new.argtypes = [ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32]
lib.planar_decompress.restype = ctypes.c_int
lib.planar_decompress.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32, ctypes.c_uint32,
    ctypes.c_uint32, ctypes.c_char_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32,
    ctypes.c_uint32, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_int]
w, h = int(sys.argv[1]), int(sys.argv[2])
data = open(sys.argv[3], "rb").read()
ctx = lib.freerdp_bitmap_planar_context_new(0, 64, 64)
out = ctypes.create_string_buffer(w * h * 4)
# PIXEL_FORMAT_BGRA32 = FREERDP_PIXEL_FORMAT(32, FREERDP_PIXEL_FORMAT_TYPE_BGRA=4, 8, 8, 8, 8)
fmt = (32 << 24) | (4 << 16) | (8 << 12) | (8 << 8) | (8 << 4) | 8
# vFlip = TRUE: what FreeRDP's client does with bitmap updates (gdi_Bitmap_Decompress).
ok = lib.planar_decompress(ctx, data, len(data), w, h, out, fmt, w * 4, 0, 0, w, h, 1)
if not ok:
    sys.exit("planar_decompress failed")
open(sys.argv[4], "wb").write(out.raw)
"#,
    )
    .unwrap();
    for (w, h, seed) in [(64u32, 64u32, 0u32), (64, 64, 3), (32, 17, 1), (8, 64, 2)] {
        let px = sample(w, h, seed);
        let c = planar::encode(w, h, |x, y| px[(y * w + x) as usize]);
        let (inp, outp) = (dir.join("in.bin"), dir.join("out.bin"));
        std::fs::write(&inp, &c).unwrap();
        let st = std::process::Command::new("python3")
            .arg(&script)
            .args([std::format!("{w}"), std::format!("{h}")])
            .arg(&inp)
            .arg(&outp)
            .status()
            .unwrap();
        assert!(st.success(), "FreeRDP refused our {w}x{h} tile");
        let got = std::fs::read(&outp).unwrap();
        let got: Vec<u32> = got.chunks(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        assert_eq!(got, px, "{w}x{h} seed {seed}");
    }
}


// ---- rdpsnd and rdpdr ------------------------------------------------------------------------

use crate::sound::{Convert, Format, Sound};

/// A client Audio Formats PDU: flags, version, formats as (tag, channels, rate, bits).
fn client_formats(flags: u32, version: u16, formats: &[(u16, u16, u32, u16)]) -> Vec<u8> {
    let mut b = Vec::new();
    b.u32(flags);
    b.u32(0);
    b.u32(0);
    b.u16(0);
    b.u16(formats.len() as u16);
    b.push(0);
    b.u16(version);
    b.push(0);
    for &(tag, ch, rate, bits) in formats {
        b.u16(tag);
        b.u16(ch);
        b.u32(rate);
        b.u32(rate * ch as u32 * bits as u32 / 8);
        b.u16(ch * bits / 8);
        b.u16(bits);
        b.u16(2);
        b.extend_from_slice(&[0xaa, 0xbb]);
    }
    let mut m = vec![0x07, 0];
    m.u16(b.len() as u16);
    m.extend_from_slice(&b);
    m
}

fn ready_sound(version: u16) -> Sound {
    let mut s = Sound::new();
    let start = s.start();
    assert_eq!(start[0], 0x07);
    assert_eq!(u16::from_le_bytes([start[2], start[3]]) as usize, start.len() - 4);
    // AAC (tag 0xff) first, then two PCM formats.
    let m = client_formats(1, version, &[(0xff, 2, 48000, 16), (1, 2, 44100, 16), (1, 1, 22050, 16)]);
    let out = s.message(&m, 1234).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0], vec![0x06, 0, 4, 0, 0xd2, 0x04, 0, 0]);
    assert!(!s.is_ready());
    assert!(s.message(&[0x06, 0, 4, 0, 0xd2, 0x04, 0, 0], 1240).unwrap().is_empty());
    assert!(s.is_ready());
    s
}

#[test]
fn sound_handshake_and_waves() {
    let mut s = ready_sound(8);
    // 44.1 kHz stereo is the client's number 1; 48 kHz stereo is converted to it.
    assert_eq!(s.choose(44100, 2), Some((1, Format { rate: 44100, channels: 2 })));
    assert_eq!(s.choose(48000, 2), Some((1, Format { rate: 44100, channels: 2 })));
    assert_eq!(s.choose(22050, 1), Some((2, Format { rate: 22050, channels: 1 })));
    let pcm: Vec<u8> = (0..16u8).collect();
    let w = s.wave(1, &pcm, 0x0001_0203).unwrap();
    assert_eq!(w.len(), 1);
    let w = &w[0];
    assert_eq!(w[0], 0x0d);
    assert_eq!(u16::from_le_bytes([w[2], w[3]]) as usize, 12 + pcm.len());
    assert_eq!(&w[4..6], &[0x03, 0x02]);
    assert_eq!(&w[6..8], &[1, 0]);
    assert_eq!(w[8], 1);
    assert_eq!(&w[12..16], &0x0001_0203u32.to_le_bytes());
    assert_eq!(&w[16..], &pcm[..]);
    assert!(s.wave(1, &vec![0; crate::sound::MAX_WAVE + 2], 0).is_err());
}

#[test]
fn sound_for_older_clients_uses_wave_info() {
    let mut s = ready_sound(6);
    let pcm: Vec<u8> = (0..16u8).collect();
    let w = s.wave(1, &pcm, 7).unwrap();
    assert_eq!(w.len(), 2);
    let (info, wave) = (&w[0], &w[1]);
    assert_eq!(info.len(), 16);
    assert_eq!(info[0], 0x02);
    // The client takes `size - 8` sample bytes: all of them.
    assert_eq!(u16::from_le_bytes([info[2], info[3]]) as usize - 8, pcm.len());
    assert_eq!(&info[12..16], &pcm[..4]);
    assert_eq!(wave.len(), pcm.len());
    assert_eq!(&wave[..4], &[0; 4]);
    assert_eq!(&wave[4..], &pcm[4..]);
}

#[test]
fn sound_refused_by_a_quiet_client() {
    let mut s = Sound::new();
    s.start();
    // Not alive.
    s.message(&client_formats(0, 8, &[(1, 2, 44100, 16)]), 0).unwrap();
    assert!(s.is_mute() && !s.is_ready());
    assert!(s.wave(0, &[0; 8], 0).is_err());
    // No PCM.
    let mut s = Sound::new();
    s.start();
    s.message(&client_formats(1, 8, &[(0x55, 2, 44100, 0)]), 0).unwrap();
    assert!(s.is_mute());
}

#[test]
fn sound_hostile_messages_never_panic() {
    let mut x = 0x1234_5678u32;
    for _ in 0..20_000 {
        let mut s = Sound::new();
        s.start();
        let len = (x % 64) as usize;
        let m: Vec<u8> = (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let mut m = m;
        if let Some(b) = m.first_mut() {
            *b = [0x07, 0x06, 0x0c, 0x05][(x % 4) as usize];
        }
        let _ = s.message(&m, 0);
    }
}

#[test]
fn convert_rates_and_channels() {
    let st = |rate| Format { rate, channels: 2 };
    let mono = |rate| Format { rate, channels: 1 };
    // Same format: the bytes as they are.
    let mut c = Convert::new(st(44100), st(44100));
    let mut out = Vec::new();
    c.push(&[1, -1, 300, -300], &mut out);
    assert_eq!(out, [1, 0, 0xff, 0xff, 0x2c, 0x01, 0xd4, 0xfe]);
    // Mono to stereo doubles; stereo to mono averages.
    let mut c = Convert::new(mono(44100), st(44100));
    out.clear();
    c.push(&[5], &mut out);
    assert_eq!(out, [5, 0, 5, 0]);
    let mut c = Convert::new(st(44100), mono(44100));
    out.clear();
    c.push(&[10, 20], &mut out);
    assert_eq!(out, [15, 0]);
    // 48 kHz to 44.1 kHz: a second of frames in 100 blocks gives a second, within a frame;
    // a constant stays constant across the blocks.
    let mut c = Convert::new(st(48000), st(44100));
    out.clear();
    let block = vec![1000i16; 480 * 2];
    for _ in 0..100 {
        c.push(&block, &mut out);
    }
    let frames = out.len() / 4;
    assert!((44099..=44101).contains(&frames), "{frames}");
    assert!(out.chunks(2).all(|b| i16::from_le_bytes([b[0], b[1]]) == 1000));
    // A ramp stays a ramp (interpolated, increasing).
    let mut c = Convert::new(mono(22050), mono(44100));
    out.clear();
    let ramp: Vec<i16> = (0..100).map(|i| i * 100).collect();
    c.push(&ramp, &mut out);
    let v: Vec<i16> = out.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    assert!(v.windows(2).all(|w| w[1] >= w[0]));
    assert!((197..=200).contains(&v.len()), "{}", v.len());
}

#[test]
fn rdpdr_handshake_refuses_devices() {
    use crate::rdpdr::Rdpdr;
    let mut d = Rdpdr::new();
    let a = d.start();
    assert_eq!(a, [0x72, 0x44, 0x6e, 0x49, 1, 0, 0x0c, 0, 1, 0, 0, 0]);
    // Announce reply: nothing yet.
    assert!(d.message(&[0x72, 0x44, 0x43, 0x43, 1, 0, 0x0c, 0, 1, 0, 0, 0]).unwrap().is_empty());
    // Client name: our capabilities and the client ID confirm.
    let out = d.message(&[0x72, 0x44, 0x4e, 0x43, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, b'x', 0]).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(&out[0][..4], &[0x72, 0x44, 0x50, 0x53]);
    assert_eq!(out[0].len(), 4 + 4 + 44);
    assert_eq!(&out[1][..4], &[0x72, 0x44, 0x43, 0x43]);
    assert!(!d.is_ready());
    d.message(&[0x72, 0x44, 0x50, 0x43, 0, 0, 0, 0]).unwrap();
    assert!(d.is_ready());
    // Two devices (a drive with 3 bytes of data, a printer): both refused.
    let mut m = vec![0x72, 0x44, 0x41, 0x44];
    m.u32(2);
    for (id, data) in [(7u32, &b"abc"[..]), (9, &b""[..])] {
        m.u32(8);
        m.u32(id);
        m.extend_from_slice(b"D:\0\0\0\0\0\0");
        m.u32(data.len() as u32);
        m.extend_from_slice(data);
    }
    let out = d.message(&m).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0], [0x72, 0x44, 0x72, 0x64, 7, 0, 0, 0, 0xbb, 0, 0, 0xc0]);
    assert_eq!(&out[1][4..8], &[9, 0, 0, 0]);
    // Truncated: an error, not a panic.
    assert!(d.message(&m[..m.len() - 3]).is_err());
}

#[test]
fn planar_leaves_out_an_opaque_alpha_plane() {
    let px = sample(64, 64, 1);
    let c = planar::encode(64, 64, |x, y| px[(y * 64 + x) as usize]);
    assert_eq!(c[0], 0x30, "RLE + no alpha");
    assert_eq!(planar::decode(&c, 64, 64).unwrap(), px);
    // One translucent pixel keeps the plane.
    let mut t = px.clone();
    t[100] = 0x80402010;
    let c = planar::encode(64, 64, |x, y| t[(y * 64 + x) as usize]);
    assert_eq!(c[0], 0x10);
    assert_eq!(planar::decode(&c, 64, 64).unwrap(), t);
}

#[test]
fn short_rows_are_padded_with_their_last_pixel() {
    let px = sample(10, 5, 2);
    let c = planar::encode_rows(12, 5, |y| &px[y as usize * 10..y as usize * 10 + 10]);
    let back = planar::decode(&c, 12, 5).unwrap();
    for y in 0..5 {
        assert_eq!(&back[y * 12..y * 12 + 10], &px[y * 10..y * 10 + 10]);
        assert_eq!(back[y * 12 + 11], px[y * 10 + 9]);
    }
}

// ---- damage grid ----------------------------------------------------------------------------

#[test]
fn dirty_merges_on_the_tile_grid() {
    use crate::update::{Dirty, Rect, TILE};
    let mut d = Dirty::new(300, 200);
    assert!(d.is_empty());
    // A dragged window's frames: each its old and new places, all overlapping.
    for i in 0..50 {
        d.add(Rect { x: 10 + i, y: 20, w: 100, h: 50 });
        d.add(Rect { x: 11 + i, y: 20, w: 100, h: 50 });
    }
    let v = d.take();
    assert!(d.is_empty() && d.take().is_empty());
    // Each changed pixel once, nothing outside the damage, no rectangle across the grid.
    let mut seen = std::vec![0u8; 300 * 200];
    for r in &v {
        assert!(r.w <= TILE && r.h <= TILE && r.x / TILE == (r.x + r.w - 1) / TILE);
        assert!(r.y / TILE == (r.y + r.h - 1) / TILE);
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                seen[(y * 300 + x) as usize] += 1;
            }
        }
    }
    for y in 0..200 {
        for x in 0..300 {
            let inside = (10..160).contains(&x) && (20..70).contains(&y);
            assert_eq!(seen[(y * 300 + x) as usize], inside as u8, "({x}, {y})");
        }
    }
    // Clipped to the screen; the whole screen; a resize forgets.
    d.add(Rect { x: 290, y: 190, w: 100, h: 100 });
    assert_eq!(
        d.take(),
        std::vec![Rect { x: 290, y: 190, w: 10, h: 2 }, Rect { x: 290, y: 192, w: 10, h: 8 }]
    );
    d.all();
    let n: u32 = d.take().iter().map(|r| r.w * r.h).sum();
    assert_eq!(n, 300 * 200);
    d.add(Rect { x: 0, y: 0, w: 5, h: 5 });
    d.resize(64, 64);
    assert!(d.is_empty());
}

// ---- screen-to-screen copy ------------------------------------------------------------------

#[test]
fn a_client_that_takes_copies_gets_them() {
    let (mut s, _) = connected(&[]);
    assert!(s.can_copy());
    s.send_copy(Rect { x: 110, y: 60, w: 400, h: 300 }, 100, 50);
    // Fast-path header (one byte of length), orders update, one ScrBlt with every field.
    let out = s.output();
    assert_eq!(
        out,
        [
            0x00, 23, 0x00, 18, 0, 1, 0, 0x09, 0x02, 0x7f, 110, 0, 60, 0, 0x90, 1, 44, 1, 0xcc,
            100, 0, 50, 0
        ]
    );
    // The Demand Active offered it too (FreeRDP drops orders a server does not list).
    let mut s = Session::new(800, 600);
    assert!(!s.can_copy());
    s.send_copy(Rect { x: 0, y: 0, w: 8, h: 8 }, 1, 1);
    assert!(s.output().is_empty());
}

#[test]
fn waiting_damage_follows_a_copy() {
    use crate::update::Dirty;
    let mut d = Dirty::new(400, 300);
    // Nothing waiting: nothing to move.
    d.copied(Rect { x: 50, y: 50, w: 100, h: 100 }, 20, 10);
    assert!(d.is_empty());
    // A waiting area inside the source lands shifted (clipped to the destination), in
    // another cell; it stays waiting where it was.
    d.add(Rect { x: 100, y: 100, w: 10, h: 10 });
    d.copied(Rect { x: 145, y: 100, w: 200, h: 200 }, 40, 40);
    let mut got = d.take();
    got.sort_by_key(|r| (r.y, r.x));
    assert_eq!(
        got,
        vec![Rect { x: 100, y: 100, w: 10, h: 10 }, Rect { x: 145, y: 140, w: 5, h: 10 }]
    );
}

#[test]
fn a_copy_and_what_it_uncovered_travel_in_one_pdu() {
    use crate::update::scrblt_and_bitmaps;
    let px = sample(200, 100, 4);
    let f = Frame { px: &px, width: 200, height: 100, stride: 200 };
    let dst = Rect { x: 30, y: 20, w: 100, h: 50 };
    let strip = [Rect { x: 20, y: 20, w: 10, h: 50 }];
    let p = scrblt_and_bitmaps(&f, dst, 20, 20, &strip, true).expect("fits");
    // Fast-path header with a two-byte length, then the orders update, then the bitmaps.
    assert_eq!(p[0], 0x00);
    assert_eq!(((p[1] as usize & 0x7f) << 8) | p[2] as usize, p.len());
    assert_eq!(&p[3..6], &[0x00, 18, 0]);
    assert_eq!(&p[6..10], &[1, 0, 0x09, 0x02]);
    assert_eq!(p[24], 0x01, "bitmap update follows the order");
    let n = u16::from_le_bytes([p[25], p[26]]) as usize;
    assert_eq!(27 + n, p.len());
    assert_eq!(&p[27..31], &[1, 0, 1, 0], "UPDATETYPE_BITMAP, one tile");
    // Too much for one PDU (random pixels over the whole screen): nothing.
    let mut x = 9u64;
    let noise: Vec<u32> = (0..200 * 100)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u32 | 0xff00_0000
        })
        .collect();
    let f = Frame { px: &noise, width: 200, height: 100, stride: 200 };
    let all = [Rect { x: 0, y: 0, w: 200, h: 100 }];
    assert!(scrblt_and_bitmaps(&f, dst, 20, 20, &all, true).is_none());
}
