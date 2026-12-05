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
    let b = it.next().unwrap();
    assert_eq!(b.name(), None);
    assert_eq!(b.rssi, None);
    assert!(it.next().is_none());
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
