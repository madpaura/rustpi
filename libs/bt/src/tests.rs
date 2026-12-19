use crate::event::Event;
use crate::h4::{Deframer, Push};
use crate::*;

fn feed(d: &mut Deframer, bytes: &[u8]) -> alloc_free::Out {
    let mut out = alloc_free::Out::default();
    for &b in bytes {
        match d.push(b) {
            Push::Packet(p) => out.add(p.kind, p.data),
            Push::Dropped => out.dropped += 1,
            Push::More => {}
        }
    }
    out
}

mod alloc_free {
    /// Packets seen, flattened (tests only).
    #[derive(Default)]
    pub struct Out {
        pub kinds: [u8; 8],
        pub lens: [usize; 8],
        pub first: [u8; 8],
        pub n: usize,
        pub dropped: usize,
    }
    impl Out {
        pub fn add(&mut self, k: u8, d: &[u8]) {
            self.kinds[self.n] = k;
            self.lens[self.n] = d.len();
            self.first[self.n] = d.first().copied().unwrap_or(0);
            self.n += 1;
        }
    }
}

#[test]
fn deframes_events_and_acl_and_resyncs() {
    let mut d = Deframer::new();
    // Junk, a Command Complete for Reset, an ACL packet of 3 bytes, an event split byte by byte.
    let bytes = [
        0x00, 0x99, 0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00, 0x02, 0x01, 0x20, 0x03, 0x00, 1, 2,
        3, 0x04, 0x0f, 0x04, 0x00, 0x01, 0x01, 0x04,
    ];
    let o = feed(&mut d, &bytes);
    assert_eq!(o.dropped, 2);
    assert_eq!(o.n, 3);
    assert_eq!(&o.kinds[..3], &[h4::EVENT, h4::ACL, h4::EVENT]);
    assert_eq!(&o.lens[..3], &[6, 7, 6]);
    assert_eq!(&o.first[..3], &[0x0e, 0x01, 0x0f]);
}

#[test]
fn oversize_acl_is_skipped_whole() {
    let mut d = Deframer::new();
    let mut bytes = [0u8; 5 + 2000 + 4];
    bytes[0] = h4::ACL;
    bytes[3..5].copy_from_slice(&2000u16.to_le_bytes());
    // Payload of 0x04s that must not be read as packets; then a real event.
    for b in &mut bytes[5..2005] {
        *b = 0x04;
    }
    bytes[2005..].copy_from_slice(&[0x04, 0x01, 0x01, 0x00]);
    let o = feed(&mut d, &bytes);
    assert_eq!(o.dropped, 1);
    assert_eq!(o.n, 1);
    assert_eq!(o.first[0], 0x01);
}

#[test]
fn command_bytes() {
    let mut out = [0u8; cmd::MAX_H4];
    let n = cmd::h4(cmd::RESET, &[], &mut out).unwrap();
    assert_eq!(&out[..n], &[0x01, 0x03, 0x0c, 0x00]);
    let p = cmd::le_scan_parameters(true, 0x10, 0x10);
    let n = cmd::h4(cmd::LE_SET_SCAN_PARAMETERS, &p, &mut out).unwrap();
    assert_eq!(&out[..n], &[0x01, 0x0b, 0x20, 7, 1, 0x10, 0, 0x10, 0, 0, 0]);
    assert!(cmd::h4(cmd::RESET, &[0; 256], &mut out).is_none());
    assert!(cmd::h4(cmd::RESET, &[1, 2], &mut out[..5]).is_none());
}

#[test]
fn command_complete_and_status() {
    // Read BD_ADDR complete: credits 1, opcode 0x1009, status 0, address.
    let p = [
        0x0e, 10, 1, 0x09, 0x10, 0, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11,
    ];
    let e = Event::parse(&p).unwrap();
    let (op, st, ret) = e.command_complete().unwrap();
    assert_eq!((op, st), (cmd::READ_BD_ADDR, 0));
    assert_eq!(
        alloc_fmt(BdAddr::from_wire(ret).unwrap()),
        *b"11:22:33:44:55:66"
    );
    let s = Event::parse(&[0x0f, 4, 0, 1, 0x01, 0x04]).unwrap();
    assert_eq!(s.command_status(), Some((cmd::INQUIRY, 0)));
    // Length mismatch.
    assert!(Event::parse(&[0x0e, 5, 1, 2]).is_none());
    // Credits-only completion.
    let c = Event::parse(&[0x0e, 3, 1, 0, 0]).unwrap();
    assert_eq!(c.command_complete(), Some((0, 0, &[][..])));
}

fn alloc_fmt(a: BdAddr) -> [u8; 17] {
    use core::fmt::Write;
    struct W([u8; 17], usize);
    impl Write for W {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for b in s.bytes() {
                *self.0.get_mut(self.1).ok_or(core::fmt::Error)? = b;
                self.1 += 1;
            }
            Ok(())
        }
    }
    let mut w = W([0; 17], 0);
    write!(w, "{a}").unwrap();
    w.0
}

#[test]
fn le_advertising_reports() {
    // Two reports: a scan response with a complete name and a mouse appearance; an advert
    // with only flags and no RSSI (127).
    let mut p = [0u8; 64];
    let mut n = 0;
    let mut put = |b: &[u8], n: &mut usize| {
        p[*n..*n + b.len()].copy_from_slice(b);
        *n += b.len();
    };
    put(&[0x3e, 0], &mut n); // code, length patched below
    put(&[0x02, 2], &mut n);
    put(&[4, 1, 1, 2, 3, 4, 5, 6], &mut n);
    put(&[11], &mut n);
    put(&[6, 0x09, b'M', b'o', b'u', b's', b'e'], &mut n);
    put(&[3, 0x19, 0xc2, 0x03], &mut n);
    put(&[(-60i8) as u8], &mut n);
    put(&[0, 0, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff], &mut n);
    put(&[3, 2, 0x01, 0x06], &mut n);
    put(&[127], &mut n);
    p[1] = (n - 2) as u8;
    let e = Event::parse(&p[..n]).unwrap();
    let mut it = e.discoveries();
    let a = it.next().unwrap();
    assert_eq!(a.name(), Some("Mouse"));
    assert_eq!(a.kind(), Some("mouse"));
    assert_eq!(a.rssi, Some(-60));
    assert_eq!((a.addr_type, a.le_event), (1, Some(4)));
    assert_eq!(a.addr.0, [1, 2, 3, 4, 5, 6]);
    assert!(a.offers_hid());
    assert_eq!(a.flags(), None);
    assert!(!a.classic_too());
    let b = it.next().unwrap();
    assert_eq!(b.name(), None);
    assert_eq!(b.rssi, None);
    // Flags 0x06: LE general discoverable, BR/EDR not supported.
    assert_eq!(b.flags(), Some(0x06));
    assert!(!b.classic_too());
    assert!(!b.offers_hid());
    assert!(it.next().is_none());
}

#[test]
fn dual_mode_and_hid_adverts() {
    let disc = |data: &'static [u8]| event::Discovery {
        addr: BdAddr([1, 2, 3, 4, 5, 6]),
        addr_type: 0,
        le_event: Some(0),
        rssi: None,
        class: None,
        paging: None,
        data,
    };
    // Earbuds: LE general discoverable + simultaneous LE and BR/EDR, a Fast Pair service.
    let buds = disc(&[2, 0x01, 0x1a, 3, 0x03, 0x2c, 0xfe]);
    assert!(buds.classic_too());
    assert!(!buds.offers_hid());
    // A keyboard that also does classic: the HID service among others.
    let kb = disc(&[2, 0x01, 0x02, 5, 0x02, 0x0f, 0x18, 0x12, 0x18]);
    assert!(kb.classic_too());
    assert!(kb.offers_hid());
    // An odd-length UUID list is read up to its last whole UUID.
    let odd = disc(&[4, 0x03, 0x12, 0x18, 0x00]);
    assert!(odd.offers_hid());
    // HID appearance category (gamepad 0x03c4) without a service list.
    assert!(disc(&[3, 0x19, 0xc4, 0x03]).offers_hid());
    // Empty flags structure: no flags.
    assert_eq!(disc(&[1, 0x01]).flags(), None);
}

#[test]
fn truncated_reports_end_quietly() {
    // Claims 3 reports, holds one partial.
    let e = Event::parse(&[0x3e, 6, 0x02, 3, 0, 0, 1, 2]).unwrap();
    assert_eq!(e.discoveries().count(), 0);
    let e = Event::parse(&[0x02, 3, 5, 1, 2]).unwrap();
    assert_eq!(e.discoveries().count(), 0);
}

#[test]
fn classic_inquiry_results() {
    // Inquiry Result with RSSI: 1 response, class 0x002540 (peripheral, keyboard).
    let mut p = [0u8; 2 + 1 + 14];
    p[0] = event::INQUIRY_RESULT_RSSI;
    p[1] = 15;
    p[2] = 1;
    p[3..9].copy_from_slice(&[6, 5, 4, 3, 2, 1]);
    p[11..14].copy_from_slice(&[0x40, 0x25, 0x00]);
    p[16] = (-70i8) as u8;
    let e = Event::parse(&p).unwrap();
    let d = e.discoveries().next().unwrap();
    assert_eq!(d.class, Some(0x002540));
    assert_eq!(d.kind(), Some("keyboard"));
    assert_eq!(d.rssi, Some(-70));
    // Extended: with an EIR holding a name.
    let mut x = [0u8; 2 + 1 + 14 + 240];
    x[0] = event::EXTENDED_INQUIRY_RESULT;
    x[1] = 255;
    x[2] = 1;
    x[16] = (-50i8) as u8;
    x[17..23].copy_from_slice(&[5, 0x09, b'P', b'h', b'o', b'n']);
    let e = Event::parse(&x).unwrap();
    let d = e.discoveries().next().unwrap();
    assert_eq!(d.name(), Some("Phon"));
}

#[test]
fn ad_structures_stop_at_padding_and_overruns() {
    let d = [2, 1, 6, 0, 9, 9];
    assert_eq!(event::ad_structures(&d).count(), 1);
    let d = [2, 1, 6, 5, 9, b'a'];
    assert_eq!(event::ad_structures(&d).count(), 1);
}

#[test]
fn hcd_records() {
    let f = [
        0x4c, 0xfc, 3, 1, 2, 3, 0x4e, 0xfc, 4, 0xff, 0xff, 0xff, 0xff,
    ];
    let r: [_; 2] = core::array::from_fn(|i| hcd::records(&f).nth(i).unwrap().unwrap());
    assert_eq!(r[0].opcode, cmd::BCM_WRITE_RAM);
    assert_eq!(r[0].params, &[1, 2, 3]);
    assert_eq!(r[1].opcode, cmd::BCM_LAUNCH_RAM);
    assert_eq!(hcd::validate(&f), Ok(2));
    assert_eq!(hcd::validate(&f[..5]), Err(0));
    assert_eq!(hcd::validate(&f[..8]), Err(6));
    assert_eq!(hcd::validate(&[]), Err(0));
}

#[test]
fn hostile_bytes_never_panic() {
    let mut seed = 0x1234_5678u32;
    let mut d = Deframer::new();
    let mut buf = [0u8; 300];
    for _ in 0..20000 {
        for b in buf.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *b = seed as u8;
        }
        for &b in &buf {
            if let Push::Packet(p) = d.push(b)
                && let Some(e) = Event::parse(p.data)
            {
                let _ = e.command_complete();
                let _ = e.command_status();
                for x in e.discoveries() {
                    let _ = (x.name(), x.kind());
                }
            }
        }
        let _ = hcd::validate(&buf);
        let _ = Event::parse(&buf[..(buf[0] as usize).min(299)]).map(|e| e.discoveries().count());
    }
}

// ---- connection-level protocols ----

use crate::gatt::{Discovery, Next};

/// Hex in the spec's notation (most significant first) to a little-endian array.
fn le<const N: usize>(hex: &str) -> [u8; N] {
    let mut out = [0u8; N];
    for i in 0..N {
        out[N - 1 - i] = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn aes() -> impl Fn(&[u8; 16], &mut [u8; 16]) {
    |k: &[u8; 16], b: &mut [u8; 16]| vibe_crypto::cipher::aes::Aes128::new(k).encrypt_block(b)
}

#[test]
fn smp_c1_s1_ah_spec_samples() {
    let aes = aes();
    // Core Vol 3 Part H 2.2.3: c1.
    let k = [0u8; 16];
    let r: [u8; 16] = le("5783D52156AD6F0E6388274EC6702EE0");
    let pres: [u8; 7] = le("05000800000302");
    let preq: [u8; 7] = le("07071000000101");
    let ia: [u8; 6] = le("A1A2A3A4A5A6");
    let ra: [u8; 6] = le("B1B2B3B4B5B6");
    let c = smp::c1(&aes, &k, &r, &preq, &pres, (1, ia), (0, ra));
    assert_eq!(c, le::<16>("1E1E3FEF878988EAD2A74DC5BEF13B86"));
    // 2.2.4: s1.
    let r1: [u8; 16] = le("000F0E0D0C0B0A091122334455667788");
    let r2: [u8; 16] = le("010203040506070899AABBCCDDEEFF00");
    assert_eq!(
        smp::s1(&aes, &k, &r1, &r2),
        le::<16>("9A1FE1F0E8B0F49B5B4216AE796DA062")
    );
    // 2.2.2: ah, and a resolvable address built from it.
    let irk: [u8; 16] = le("EC0234A357C8AD05341010A60A397D9B");
    let prand: [u8; 3] = le("708194");
    assert_eq!(smp::ah(&aes, &irk, prand), le::<3>("0DFBAA"));
    let addr = [0xaa, 0xfb, 0x0d, 0x94, 0x81, 0x70];
    assert!(smp::resolves(&aes, &irk, &addr));
    assert!(!smp::resolves(&aes, &[1; 16], &addr));
}

#[test]
fn smp_methods_and_keys() {
    use smp::*;
    assert_eq!(
        method(IO_DISPLAY_ONLY, IO_KEYBOARD_ONLY, true),
        Method::PasskeyShown
    );
    assert_eq!(
        method(IO_DISPLAY_ONLY, IO_NO_INPUT_NO_OUTPUT, true),
        Method::JustWorks
    );
    assert_eq!(
        method(IO_DISPLAY_ONLY, IO_KEYBOARD_ONLY, false),
        Method::JustWorks
    );
    assert_eq!(
        method(IO_DISPLAY_ONLY, IO_KEYBOARD_DISPLAY, true),
        Method::PasskeyShown
    );
    assert_eq!(tk(Some(123456))[..4], 123456u32.to_le_bytes());
    let mut k = Keys::default();
    assert!(!k.complete(KEY_ENC | KEY_ID));
    let mut enc = [0u8; 17];
    enc[0] = ENCRYPTION_INFORMATION;
    enc[1] = 7;
    assert!(k.take(&enc));
    assert!(!k.complete(KEY_ENC), "LTK without its EDIV/Rand");
    assert!(k.take(&[MASTER_IDENTIFICATION, 0x34, 0x12, 1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(k.complete(KEY_ENC));
    assert_eq!((k.ediv, k.rand), (0x1234, [1, 2, 3, 4, 5, 6, 7, 8]));
    assert!(!k.complete(KEY_ENC | KEY_ID));
    let mut irk = [9u8; 17];
    irk[0] = IDENTITY_INFORMATION;
    assert!(k.take(&irk));
    assert!(k.take(&[IDENTITY_ADDRESS_INFORMATION, 1, 1, 2, 3, 4, 5, 0xc6]));
    assert!(k.complete(KEY_ENC | KEY_ID));
    assert_eq!(k.identity, Some((1, [1, 2, 3, 4, 5, 0xc6])));
    assert!(!k.take(&[ENCRYPTION_INFORMATION, 1]), "short PDU");
    assert_eq!(
        pairing_request(IO_DISPLAY_ONLY, true),
        [1, 0, 0, 5, 16, 0, 3]
    );
}

#[test]
fn l2cap_reassembly_and_frames() {
    let mut out = [0u8; 64];
    let n = l2cap::h4_frame(0x40, l2cap::CID_ATT, &[0x0a, 0x10, 0x00], &mut out).unwrap();
    assert_eq!(&out[..n], &[2, 0x40, 0x00, 7, 0, 3, 0, 4, 0, 0x0a, 0x10, 0]);
    let mut r = l2cap::Reassembler::new();
    // A frame of 5 payload bytes in two fragments (start flushable, then continuation).
    let a1 = l2cap::Acl::parse(&[0x40, 0x20, 5, 0, 5, 0, 4, 0, 0x1b]).unwrap();
    assert_eq!((a1.handle, a1.pb), (0x40, l2cap::PB_FIRST_FLUSHABLE));
    assert!(r.push(&a1).is_none());
    let a2 = l2cap::Acl::parse(&[0x40, 0x10, 4, 0, 0x12, 0, 1, 2]).unwrap();
    let (cid, p) = r.push(&a2).unwrap();
    assert_eq!((cid, p), (4, &[0x1b, 0x12, 0, 1, 2][..]));
    // A continuation without a start is dropped; a length mismatch rejected at parse.
    assert!(r.push(&a2).is_none());
    assert_eq!(r.dropped, 1);
    assert!(l2cap::Acl::parse(&[0x40, 0x20, 9, 0, 1]).is_none());
    // Connection parameters.
    let req = [0x12, 7, 8, 0, 6, 0, 12, 0, 30, 0, 200, 1];
    let (id, p) = l2cap::conn_param_request(&req).unwrap();
    assert_eq!((id, p), (7, [6, 12, 30, 456]));
    assert!(l2cap::conn_params_valid(p));
    assert!(
        !l2cap::conn_params_valid([6, 12, 30, 20]),
        "timeout below the interval"
    );
    assert!(!l2cap::conn_params_valid([12, 6, 0, 100]));
}

#[test]
fn att_answers_and_entries() {
    let mtu = att::answer_request(&[att::EXCHANGE_MTU_REQ, 0x00, 0x02]).unwrap();
    assert_eq!(mtu.bytes(), &[att::EXCHANGE_MTU_RSP, 23, 0]);
    let nf =
        att::answer_request(&[att::READ_BY_GROUP_TYPE_REQ, 1, 0, 0xff, 0xff, 0, 0x28]).unwrap();
    assert_eq!(nf.bytes(), &[1, 0x10, 1, 0, att::ERR_ATTRIBUTE_NOT_FOUND]);
    assert!(att::answer_request(&[att::HANDLE_VALUE_NTF, 3, 0, 1]).is_none());
    assert!(att::answer_request(&[att::WRITE_CMD, 3, 0, 1]).is_none());
    assert_eq!(
        att::answer_request(&[att::HANDLE_VALUE_IND, 3, 0])
            .unwrap()
            .bytes(),
        &[att::HANDLE_VALUE_CFM]
    );
    assert_eq!(
        att::notification(&[0x1b, 0x2a, 0, 9, 8]),
        Some((0x2a, &[9, 8][..]))
    );
    let rsp = [
        att::READ_BY_TYPE_RSP,
        7,
        1,
        0,
        2,
        3,
        0,
        0x4b,
        0x2a,
        4,
        0,
        0x1a,
    ];
    assert_eq!(
        att::entries(&rsp).count(),
        1,
        "the trailing partial entry is ignored"
    );
    assert_eq!(
        att::entries(&[att::FIND_INFORMATION_RSP, 9, 1, 2]).count(),
        0
    );
    assert_eq!(att::entries(&[att::READ_BY_TYPE_RSP, 0, 1, 2]).count(), 0);
    assert_eq!(att::entries(&[]).count(), 0);
}

/// A scripted keyboard: GAP service 1..5, HID service 0x10..0x1f with a report map (30
/// bytes: two reads), one input report (id 1, notify, CCCD 0x16, reference 0x17) and one
/// output report (id 1, LEDs: not subscribed).
fn keyboard(req: &[u8]) -> alloc::vec::Vec<u8> {
    use alloc::vec;
    let h = |i: usize| u16::from_le_bytes([req[i], req[i + 1]]);
    match req[0] {
        att::READ_BY_GROUP_TYPE_REQ if h(1) == 1 => vec![
            0x11, 6, 1, 0, 5, 0, 0x00, 0x18, 0x10, 0, 0x1f, 0, 0x12, 0x18,
        ],
        att::READ_BY_GROUP_TYPE_REQ => vec![1, 0x10, 0x20, 0, att::ERR_ATTRIBUTE_NOT_FOUND],
        att::READ_BY_TYPE_REQ if h(1) == 0x10 => vec![
            0x09, 7, //
            0x11, 0, 0x02, 0x12, 0, 0x4b, 0x2a, // report map, read
            0x13, 0, 0x1a, 0x14, 0, 0x4d, 0x2a, // input report: read, notify, write
        ],
        att::READ_BY_TYPE_REQ if h(1) == 0x14 => {
            vec![0x09, 7, 0x18, 0, 0x0e, 0x19, 0, 0x4d, 0x2a]
        }
        att::READ_BY_TYPE_REQ => vec![1, 8, 0x19, 0, att::ERR_ATTRIBUTE_NOT_FOUND],
        att::FIND_INFORMATION_REQ if h(1) == 0x10 => vec![
            0x05, 1, 0x14, 0, 0x4d, 0x2a, 0x16, 0, 0x02, 0x29, 0x17, 0, 0x08, 0x29, 0x19, 0, 0x4d,
            0x2a, 0x1a, 0, 0x08, 0x29,
        ],
        att::FIND_INFORMATION_REQ => vec![1, 4, 0x1b, 0, att::ERR_ATTRIBUTE_NOT_FOUND],
        att::READ_REQ if h(1) == 0x12 => {
            let mut v = vec![0x0b];
            v.extend((0..22).map(|i| i as u8));
            v
        }
        att::READ_BLOB_REQ if h(1) == 0x12 && h(3) == 22 => {
            let mut v = vec![0x0d];
            v.extend(22..30u8);
            v
        }
        att::READ_REQ if h(1) == 0x17 => vec![0x0b, 1, 1],
        att::READ_REQ if h(1) == 0x1a => vec![0x0b, 1, 2],
        att::WRITE_REQ if h(1) == 0x16 && req[3..] == [1, 0] => vec![0x13],
        _ => panic!("unexpected request {:02x?}", req),
    }
}

#[test]
fn hogp_discovery_against_a_scripted_keyboard() {
    let (mut d, mut req) = Discovery::start();
    for _ in 0..32 {
        match d.on_response(&keyboard(req.bytes())) {
            Next::Send(r) => req = r,
            Next::Done(s) => {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].report_map, (0..30).collect::<alloc::vec::Vec<u8>>());
                assert_eq!(s[0].inputs, [(0x14, 1)]);
                return;
            }
            other => panic!("{other:?}"),
        }
    }
    panic!("discovery did not finish");
}

#[test]
fn hogp_discovery_asks_for_security_and_reports_no_hid() {
    let (mut d, _) = Discovery::start();
    assert_eq!(
        d.on_response(&[1, 0x10, 1, 0, att::ERR_INSUFFICIENT_ENCRYPTION]),
        Next::NeedSecurity
    );
    let (mut d, _) = Discovery::start();
    let r = d.on_response(&[0x11, 6, 1, 0, 0xff, 0xff, 0x00, 0x18]);
    assert_eq!(r, Next::Fail(crate::gatt::NO_HID));
}

#[test]
fn hogp_hostile_responses_never_panic() {
    let mut seed = 0xdead_beefu32;
    for _ in 0..20000 {
        let (mut d, _) = Discovery::start();
        for _ in 0..8 {
            let mut p = [0u8; 23];
            for b in p.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                *b = seed as u8;
            }
            // Mostly plausible opcodes.
            p[0] = [0x01, 0x05, 0x09, 0x0b, 0x0d, 0x11, 0x13][(seed % 7) as usize];
            let len = 1 + (seed >> 8) as usize % 22;
            if !matches!(d.on_response(&p[..len]), Next::Send(_)) {
                break;
            }
        }
    }
}
