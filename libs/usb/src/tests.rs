//! Host tests: known-good wire bytes, QEMU's real descriptors, decoding, and no-panic sweeps.

use crate::desc::*;
use crate::hid::*;
use crate::setup::*;

// ---- samples (QEMU hw/usb/dev-hid.c and dev-hub.c, HID 1.11) -------------------------------

const QEMU_MOUSE_REPORT_DESC: [u8; 52] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x03,
    0x81, 0x06, 0xc0, 0xc0,
];

const QEMU_TABLET_REPORT_DESC: [u8; 74] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xff, 0x7f, 0x35, 0x00, 0x46, 0xff, 0x7f,
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x35, 0x00,
    0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0xc0,
];

const QEMU_KBD_REPORT_DESC: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x75, 0x01, 0x95, 0x08, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7,
    0x15, 0x00, 0x25, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0xff, 0x05, 0x07, 0x19, 0x00, 0x29, 0xff, 0x81, 0x00, 0xc0,
];

/// Keyboard (report id 1, NKRO-less) plus consumer control (report id 2), like many real boards.
const KBD_IDS_REPORT_DESC: [u8; 78] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00,
    0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0, 0x05,
    0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x02, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x09,
    0xe9, 0x09, 0xea, 0x09, 0xe2, 0x09, 0xcd, 0x81, 0x02, 0x95, 0x04, 0x81, 0x03, 0xc0,
];

/// 16-bit relative X/Y, 8-bit wheel and Consumer AC Pan (a typical modern mouse).
const WHEEL_MOUSE_REPORT_DESC: [u8; 72] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x03,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02,
    0x81, 0x06, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0x05, 0x0c,
    0x0a, 0x38, 0x02, 0x95, 0x01, 0x81, 0x06, 0xc0,
];

const QEMU_KBD_DEVICE: [u8; 18] = [
    0x12, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x08, 0x27, 0x06, 0x01, 0x00, 0x00, 0x00, 0x01, 0x03,
    0x04, 0x01,
];

const QEMU_KBD_CONFIG: [u8; 34] = [
    0x09, 0x02, 0x22, 0x00, 0x01, 0x01, 0x05, 0xa0, 0x32, // configuration
    0x09, 0x04, 0x00, 0x00, 0x01, 0x03, 0x01, 0x01, 0x00, // interface: HID boot keyboard
    0x09, 0x21, 0x11, 0x01, 0x00, 0x01, 0x22, 0x3f, 0x00, // HID, report descriptor 63 bytes
    0x07, 0x05, 0x81, 0x03, 0x08, 0x00, 0x0a, // endpoint 1 IN interrupt
];

const QEMU_MOUSE_CONFIG: [u8; 34] = [
    0x09, 0x02, 0x22, 0x00, 0x01, 0x01, 0x04, 0xa0, 0x32, 0x09, 0x04, 0x00, 0x00, 0x01, 0x03, 0x01,
    0x02, 0x00, 0x09, 0x21, 0x01, 0x00, 0x00, 0x01, 0x22, 0x34, 0x00, 0x07, 0x05, 0x81, 0x03, 0x04,
    0x00, 0x0a,
];

const QEMU_TABLET_CONFIG: [u8; 34] = [
    0x09, 0x02, 0x22, 0x00, 0x01, 0x01, 0x05, 0xa0, 0x32, 0x09, 0x04, 0x00, 0x00, 0x01, 0x03, 0x00,
    0x00, 0x00, 0x09, 0x21, 0x01, 0x00, 0x00, 0x01, 0x22, 0x4a, 0x00, 0x07, 0x05, 0x81, 0x03, 0x08,
    0x00, 0x0a,
];

/// usb-hub: bLength 10, 8 ports, per-port OC, 2 ms power-on, DeviceRemovable x2, PortPwrCtrlMask.
const QEMU_HUB_DESC: [u8; 10] = [0x0a, 0x29, 0x08, 0x0a, 0x00, 0x01, 0x00, 0x00, 0x00, 0xff];

const REPORT_DESCS: [&[u8]; 7] = [
    &QEMU_MOUSE_REPORT_DESC,
    &QEMU_TABLET_REPORT_DESC,
    &QEMU_KBD_REPORT_DESC,
    &KBD_IDS_REPORT_DESC,
    &WHEEL_MOUSE_REPORT_DESC,
    &BOOT_KEYBOARD,
    &BOOT_MOUSE,
];

fn decode(dec: &mut Decoder, d: &ReportDescriptor, report: &[u8]) -> ([Event; 16], usize) {
    let mut evs = [Event {
        ev_type: 9,
        code: 0,
        value: 0,
    }; 16];
    let mut i = 0;
    let n = dec.decode(d, report, &mut |e| {
        if let Some(slot) = evs.get_mut(i) {
            *slot = e;
        }
        i += 1;
    });
    assert_eq!(n, i);
    (evs, n)
}

fn ev(ev_type: u16, code: u16, value: i32) -> Event {
    Event {
        ev_type,
        code,
        value,
    }
}

fn check(evs: ([Event; 16], usize), want: &[Event]) {
    assert_eq!(&evs.0[..evs.1], want);
}

const SYN: Event = Event {
    ev_type: EV_SYN,
    code: SYN_REPORT,
    value: 0,
};

// ---- setup ---------------------------------------------------------------------------------

#[test]
fn setup_bytes() {
    let b = |s: Setup| s.to_bytes();
    assert_eq!(
        b(Setup::get_descriptor(desc_type::DEVICE, 0, 18)),
        [0x80, 6, 0, 1, 0, 0, 18, 0]
    );
    assert_eq!(
        b(Setup::get_descriptor(desc_type::CONFIGURATION, 0, 0x0123)),
        [0x80, 6, 0, 2, 0, 0, 0x23, 1]
    );
    assert_eq!(b(Setup::set_address(7)), [0, 5, 7, 0, 0, 0, 0, 0]);
    assert_eq!(b(Setup::set_configuration(1)), [0, 9, 1, 0, 0, 0, 0, 0]);
    assert_eq!(
        b(Setup::hid_report_descriptor(1, 63)),
        [0x81, 6, 0, 0x22, 1, 0, 63, 0]
    );
    assert_eq!(
        b(Setup::hid_set_idle(2, 0, 0)),
        [0x21, 0x0a, 0, 0, 2, 0, 0, 0]
    );
    assert_eq!(
        b(Setup::hid_set_idle(0, 5, 3)),
        [0x21, 0x0a, 3, 5, 0, 0, 0, 0]
    );
    assert_eq!(
        b(Setup::hid_set_protocol(0, false)),
        [0x21, 0x0b, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        b(Setup::hid_set_protocol(0, true)),
        [0x21, 0x0b, 1, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        b(Setup::hub_descriptor(71)),
        [0xa0, 6, 0, 0x29, 0, 0, 71, 0]
    );
    assert_eq!(b(Setup::hub_port_status(1)), [0xa3, 0, 0, 0, 1, 0, 4, 0]);
    assert_eq!(
        b(Setup::hub_set_port_feature(2, port_feature::RESET)),
        [0x23, 3, 4, 0, 2, 0, 0, 0]
    );
    assert_eq!(
        b(Setup::hub_clear_port_feature(3, port_feature::C_CONNECTION)),
        [0x23, 1, 16, 0, 3, 0, 0, 0]
    );
    assert!(Setup::get_descriptor(1, 0, 8).is_in());
    assert!(!Setup::set_address(1).is_in());
    assert!(!Setup::hub_set_port_feature(1, 8).is_in());
}

// ---- descriptors ---------------------------------------------------------------------------

#[test]
fn device_descriptor() {
    let d = DeviceDescriptor::parse(&QEMU_KBD_DEVICE).unwrap();
    assert_eq!(
        (d.usb, d.max_packet0, d.vendor, d.product),
        (0x0100, 8, 0x0627, 1)
    );
    assert_eq!(d.num_configurations, 1);
    assert_eq!(
        DeviceDescriptor::max_packet0(&QEMU_KBD_DEVICE[..8]),
        Some(8)
    );
    assert_eq!(DeviceDescriptor::max_packet0(&QEMU_KBD_DEVICE[..7]), None);
    assert_eq!(
        DeviceDescriptor::parse(&QEMU_KBD_DEVICE[..17]),
        Err(DescError::Short)
    );
    let mut bad = QEMU_KBD_DEVICE;
    bad[1] = 2;
    assert_eq!(DeviceDescriptor::parse(&bad), Err(DescError::BadType));
    bad = QEMU_KBD_DEVICE;
    bad[0] = 9;
    assert_eq!(DeviceDescriptor::parse(&bad), Err(DescError::BadLength));
}

#[test]
fn configurations() {
    for (cfg, subclass, protocol, report, mps) in [
        (&QEMU_KBD_CONFIG, 1, 1, 63, 8),
        (&QEMU_MOUSE_CONFIG, 1, 2, 52, 4),
        (&QEMU_TABLET_CONFIG, 0, 0, 74, 8),
    ] {
        assert_eq!(Configuration::total_length(&cfg[..9]), Some(34));
        assert_eq!(Configuration::total_length(&cfg[..8]), None);
        let c = Configuration::parse(cfg).unwrap();
        assert_eq!((c.value, c.attributes, c.max_power_2ma), (1, 0xa0, 50));
        let i = c.interfaces[0].unwrap();
        assert!(c.interfaces[1].is_none());
        assert_eq!(
            (i.class, i.subclass, i.protocol),
            (class::HID, subclass, protocol)
        );
        assert_eq!(i.hid_report_len, Some(report));
        let e = i.endpoints[0].unwrap();
        assert!(i.endpoints[1].is_none());
        assert_eq!(
            (e.number(), e.is_in(), e.transfer, e.max_packet),
            (1, true, TransferType::Interrupt, mps)
        );
        assert_eq!(e.interval, 10);
    }
}

#[test]
fn configuration_quirks() {
    // Alternate settings other than 0 are skipped, along with their endpoints.
    let mut v = [0u8; 50];
    v[..34].copy_from_slice(&QEMU_KBD_CONFIG);
    v[34..43].copy_from_slice(&[9, 4, 0, 1, 1, 3, 1, 1, 0]);
    v[43..50].copy_from_slice(&[7, 5, 0x82, 2, 64, 0, 0]);
    v[2] = 50;
    let c = Configuration::parse(&v).unwrap();
    assert!(c.interfaces[1].is_none());
    assert!(c.interfaces[0].unwrap().endpoints[1].is_none());
    // Truncated blob and zero-length descriptors are errors, not hangs.
    assert_eq!(
        Configuration::parse(&QEMU_KBD_CONFIG[..30]),
        Err(DescError::Short)
    );
    let mut z = QEMU_KBD_CONFIG;
    z[9] = 0;
    assert_eq!(Configuration::parse(&z), Err(DescError::BadLength));
    // Descriptor longer than the blob.
    let mut l = QEMU_KBD_CONFIG;
    l[27] = 20;
    assert_eq!(Configuration::parse(&l), Err(DescError::BadLength));
    // Unknown descriptor types are ignored.
    let mut u = QEMU_KBD_CONFIG;
    u[19] = 0x77;
    assert!(Configuration::parse(&u).is_ok());
    // More than 8 interfaces / 4 endpoints: surplus ignored.
    let mut big = [0u8; 9 + 10 * 16 + 6 * 7];
    let blen = big.len() as u8;
    big[..9].copy_from_slice(&[9, 2, blen, 0, 10, 1, 0, 0x80, 50]);
    let mut p = 9;
    for n in 0..10u8 {
        big[p..p + 9].copy_from_slice(&[9, 4, n, 0, 6, 3, 0, 0, 0]);
        p += 9;
    }
    for _ in 0..6 {
        big[p..p + 7].copy_from_slice(&[7, 5, 0x81, 3, 8, 0, 1]);
        p += 7;
    }
    big[2] = p as u8;
    let c = Configuration::parse(&big[..p]).unwrap();
    assert!(c.interfaces.iter().all(|i| i.is_some()));
    // Endpoints belong to the last interface seen (number 9, which was dropped): none stored.
    assert!(
        c.interfaces
            .iter()
            .flatten()
            .all(|i| i.endpoints[0].is_none())
    );
}

#[test]
fn superspeed_companions() {
    // A SuperSpeed bulk-only mass storage interface plus an interrupt endpoint (USB 3.2
    // 9.6.6/9.6.7 layouts): each endpoint is followed by its companion, except the last one,
    // whose companion is separated from it by an unknown descriptor and so describes nothing.
    #[rustfmt::skip]
    let cfg: [u8; 62] = [
        9, 2, 62, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 3, 8, 6, 0x50, 0,
        7, 5, 0x81, 2, 0x00, 0x04, 0,   // bulk IN, 1024
        6, 0x30, 15, 0, 0, 0,           // burst 16
        7, 5, 0x02, 2, 0x00, 0x04, 0,   // bulk OUT, 1024
        6, 0x30, 7, 4, 0, 0,            // burst 8, 2^4 streams
        7, 5, 0x83, 3, 0x02, 0x00, 8,   // interrupt IN, 2 bytes
        5, 0x77, 0, 0, 0,               // unknown
        6, 0x30, 0, 0, 2, 0,            // orphan companion
    ];
    let c = Configuration::parse(&cfg).unwrap();
    let i = c.interfaces[0].unwrap();
    let e: [Endpoint; 3] = [
        i.endpoints[0].unwrap(),
        i.endpoints[1].unwrap(),
        i.endpoints[2].unwrap(),
    ];
    assert_eq!(
        (e[0].address, e[0].max_packet, e[0].extra_transactions),
        (0x81, 1024, 0)
    );
    let c0 = e[0].companion.unwrap();
    assert_eq!(
        (c0.max_burst, c0.attributes, c0.bytes_per_interval),
        (15, 0, 0)
    );
    let c1 = e[1].companion.unwrap();
    assert_eq!((c1.max_burst, c1.max_streams_exp()), (7, 4));
    assert_eq!(e[2].companion, None);
    assert_eq!((e[2].transfer, e[2].interval), (TransferType::Interrupt, 8));

    // Standalone parse: wBytesPerInterval little-endian, isochronous Mult in bits 0..1.
    let comp = SsEndpointCompanion::parse(&[6, 0x30, 3, 0x82, 0x00, 0x0c]).unwrap();
    assert_eq!((comp.bytes_per_interval, comp.mult()), (0x0c00, 2));
    assert_eq!(
        SsEndpointCompanion::parse(&[6, 0x30, 0, 0, 0]),
        Err(DescError::Short)
    );
    assert_eq!(
        SsEndpointCompanion::parse(&[5, 0x30, 0, 0, 0, 0]),
        Err(DescError::BadLength)
    );

    // A malformed companion is skipped like any unknown descriptor, not an error.
    let mut bad = cfg;
    bad[25] = 4; // first companion claims 4 bytes...
    bad[29] = 2; // ...and the remaining 2 become a 2-byte filler descriptor
    bad[30] = 0x77;
    let c = Configuration::parse(&bad).unwrap();
    let i = c.interfaces[0].unwrap();
    assert_eq!(i.endpoints[0].unwrap().companion, None);
    assert!(i.endpoints[1].unwrap().companion.is_some());

    // A companion after an endpoint that was not stored (alternate setting 1) attaches to
    // nothing, in particular not to the last stored endpoint.
    #[rustfmt::skip]
    let alt: [u8; 47] = [
        9, 2, 47, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 3, 0, 0, 0,
        7, 5, 0x81, 3, 8, 0, 4,
        9, 4, 0, 1, 1, 3, 0, 0, 0,
        7, 5, 0x82, 3, 8, 0, 4,
        6, 0x30, 9, 0, 8, 0,
    ];
    let c = Configuration::parse(&alt).unwrap();
    assert_eq!(
        c.interfaces[0].unwrap().endpoints[0].unwrap().companion,
        None
    );

    // High-speed high-bandwidth isochronous: wMaxPacketSize 0x1400 = 2 extra transactions of
    // 1024 bytes (USB 2.0 9.6.6).
    #[rustfmt::skip]
    let hb: [u8; 25] = [
        9, 2, 25, 0, 1, 1, 0, 0x80, 50,
        9, 4, 0, 0, 1, 0xe, 2, 0, 0,
        7, 5, 0x81, 1, 0x00, 0x14, 1,
    ];
    let e = Configuration::parse(&hb).unwrap().interfaces[0]
        .unwrap()
        .endpoints[0]
        .unwrap();
    assert_eq!((e.max_packet, e.extra_transactions), (1024, 2));
}

#[test]
fn hub_descriptor() {
    let h = HubDescriptor::parse(&QEMU_HUB_DESC).unwrap();
    assert_eq!(
        (
            h.ports,
            h.characteristics,
            h.power_on_to_good_2ms,
            h.removable
        ),
        (8, 0x0a, 1, 0)
    );
    assert_eq!(h.tt_think_time_bits(), 8);
    let mut d = QEMU_HUB_DESC;
    d[3] = 0x60; // think time field = 3
    d[7] = 0b0000_0110;
    let h = HubDescriptor::parse(&d).unwrap();
    assert_eq!(h.tt_think_time_bits(), 32);
    assert_eq!(h.removable, 0b110);
    assert_eq!(
        HubDescriptor::parse(&QEMU_HUB_DESC[..6]),
        Err(DescError::Short)
    );
    // bLength cuts the DeviceRemovable bytes off.
    d[0] = 7;
    assert_eq!(HubDescriptor::parse(&d).unwrap().removable, 0);
}

#[test]
fn port_status() {
    let s = PortStatus::parse(&[0x03, 0x05, 0x01, 0x00]).unwrap();
    assert!(s.connected() && s.enabled() && s.powered() && !s.resetting() && !s.over_current());
    assert_eq!(s.speed(), Speed::High);
    assert!(s.connection_changed() && !s.enable_changed());
    let low = PortStatus {
        status: 0x0301,
        change: 0x0010,
    };
    assert_eq!(low.speed(), Speed::Low);
    assert!(low.reset_changed());
    assert_eq!(
        PortStatus {
            status: 0x101,
            change: 0
        }
        .speed(),
        Speed::Full
    );
    assert_eq!(PortStatus::parse(&[1, 2, 3]), None);
}

// ---- key table -----------------------------------------------------------------------------

#[test]
fn key_table() {
    let want = [
        (0x04, 30),
        (0x1d, 44),
        (0x1e, 2),
        (0x27, 11),
        (0x28, 28),
        (0x29, 1),
        (0x2a, 14),
        (0x2b, 15),
        (0x2c, 57),
        (0x3a, 59),
        (0x45, 88),
        (0x4f, 106),
        (0x50, 105),
        (0x51, 108),
        (0x52, 103),
        (0x53, 69),
        (0x54, 98),
        (0x58, 96),
        (0x59, 79),
        (0x62, 82),
        (0x63, 83),
        (0x64, 86),
        (0x87, 89),
        (0x89, 124),
        (0xe0, 29),
        (0xe1, 42),
        (0xe2, 56),
        (0xe3, 125),
        (0xe4, 97),
        (0xe5, 54),
        (0xe6, 100),
        (0xe7, 126),
    ];
    for (usage, code) in want {
        assert_eq!(key_code(usage), Some(code), "usage {usage:#x}");
    }
    for usage in [0, 1, 2, 3, 0x82, 0xa0, 0xe8, 0xffff] {
        assert_eq!(key_code(usage), None, "usage {usage:#x}");
    }
    // Letters a..z are KEY_A..KEY_Z in qwerty order.
    let qwerty = "abcdefghijklmnopqrstuvwxyz";
    let codes = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    for (i, _) in qwerty.char_indices() {
        assert_eq!(key_code(4 + i as u16), Some(codes[i]));
    }
    // Every code is unique except the two backslash usages (0x31, 0x32).
    for a in 0..0xe8u16 {
        for b in a + 1..0xe8 {
            if let (Some(x), Some(y)) = (key_code(a), key_code(b)) {
                assert!(x != y || (a, b) == (0x31, 0x32));
            }
        }
    }
}

// ---- report descriptors --------------------------------------------------------------------

#[test]
fn descriptor_properties() {
    let m = ReportDescriptor::parse(&QEMU_MOUSE_REPORT_DESC).unwrap();
    assert_eq!(m.role(), Role::Mouse);
    assert_eq!(m.abs_range(0), None);
    assert!(!m.uses_report_ids());
    assert_eq!(m.max_input_report_len(), 4);

    let t = ReportDescriptor::parse(&QEMU_TABLET_REPORT_DESC).unwrap();
    assert_eq!(t.role(), Role::Tablet);
    assert_eq!(t.abs_range(0), Some((0, 0x7fff)));
    assert_eq!(t.abs_range(1), Some((0, 0x7fff)));
    assert_eq!(t.abs_range(2), None);
    assert_eq!(t.max_input_report_len(), 6);

    let k = ReportDescriptor::parse(&QEMU_KBD_REPORT_DESC).unwrap();
    assert_eq!(k.role(), Role::Keyboard);
    assert_eq!(k.max_input_report_len(), 8);

    let ids = ReportDescriptor::parse(&KBD_IDS_REPORT_DESC).unwrap();
    assert_eq!(ids.role(), Role::Keyboard);
    assert!(ids.uses_report_ids());
    assert_eq!(ids.max_input_report_len(), 9);

    let w = ReportDescriptor::parse(&WHEEL_MOUSE_REPORT_DESC).unwrap();
    assert_eq!(w.role(), Role::Mouse);
    assert_eq!(w.max_input_report_len(), 7);

    assert_eq!(ReportDescriptor::boot_keyboard().role(), Role::Keyboard);
    assert_eq!(ReportDescriptor::boot_keyboard().max_input_report_len(), 8);
    assert_eq!(ReportDescriptor::boot_mouse().role(), Role::Mouse);
    assert_eq!(ReportDescriptor::boot_mouse().max_input_report_len(), 3);
    assert_eq!(ReportDescriptor::parse(&[]).unwrap().role(), Role::Other);
    // Usage page Consumer, application collection: not a pointer or keyboard.
    let other = [0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0xc0];
    assert_eq!(ReportDescriptor::parse(&other).unwrap().role(), Role::Other);
}

#[test]
fn parser_errors_and_state() {
    use HidError::*;
    assert_eq!(ReportDescriptor::parse(&[0x05]).unwrap_err(), Truncated);
    assert_eq!(
        ReportDescriptor::parse(&[0x26, 0xff]).unwrap_err(),
        Truncated
    );
    assert_eq!(ReportDescriptor::parse(&[0xc0]).unwrap_err(), BadItem);
    assert_eq!(ReportDescriptor::parse(&[0xb4]).unwrap_err(), BadItem); // Pop on empty stack
    assert_eq!(ReportDescriptor::parse(&[0x85, 0x00]).unwrap_err(), BadItem);
    assert_eq!(
        ReportDescriptor::parse(&[0xa4, 0xa4, 0xa4, 0xa4, 0xa4]).unwrap_err(),
        BadItem
    );
    assert_eq!(
        ReportDescriptor::parse(&[0xfe, 0x05, 0x10, 1, 2]).unwrap_err(),
        Truncated
    );
    // Fields over 32 bits that we would need to decode.
    let wide = [0x05, 0x01, 0x09, 0x30, 0x75, 0x40, 0x95, 0x01, 0x81, 0x06];
    assert_eq!(ReportDescriptor::parse(&wide).unwrap_err(), Unsupported);
    // More than 8 report ids.
    let mut v = [0u8; 9 * 8];
    for (n, c) in v.chunks_mut(8).enumerate() {
        c.copy_from_slice(&[0x85, n as u8 + 1, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02]);
    }
    assert_eq!(ReportDescriptor::parse(&v).unwrap_err(), TooManyFields);
    // Too many useful fields.
    let mut f = [0u8; 49 * 12];
    for c in f.chunks_mut(12) {
        c.copy_from_slice(&[
            0x05, 0x09, 0x09, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x05, 0x01,
        ]);
    }
    assert_eq!(ReportDescriptor::parse(&f).unwrap_err(), TooManyFields);
}

#[test]
fn push_pop_and_long_items() {
    // Push, change size, Pop restores it; a long item in the middle is skipped.
    let d = [
        0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0xa4,
        0x75, 0x08, 0xb4, 0xfe, 0x02, 0x10, 0xaa, 0xbb, 0x81, 0x02,
    ];
    let desc = ReportDescriptor::parse(&d).unwrap();
    assert_eq!(desc.max_input_report_len(), 1);
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &desc, &[0b101]),
        &[ev(EV_KEY, 0x110, 1), ev(EV_KEY, 0x112, 1), SYN],
    );
}

// ---- decoding ------------------------------------------------------------------------------

#[test]
fn keyboard_press_release() {
    let d = ReportDescriptor::parse(&QEMU_KBD_REPORT_DESC).unwrap();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[0, 0, 4, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 1), SYN],
    );
    // Unchanged report: nothing, and in particular no lone SYN.
    check(decode(&mut dec, &d, &[0, 0, 4, 0, 0, 0, 0, 0]), &[]);
    check(
        decode(&mut dec, &d, &[2, 0, 4, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 42, 1), SYN],
    );
    check(
        decode(&mut dec, &d, &[2, 0, 0, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 0), SYN],
    );
    // Phantom states keep the previous state, even with a real key present.
    for phantom in [1u8, 2, 3] {
        check(decode(&mut dec, &d, &[0, 0, 5, phantom, 0, 0, 0, 0]), &[]);
    }
    check(decode(&mut dec, &d, &[2, 0, 0, 0, 0, 0, 0, 0]), &[]);
    check(decode(&mut dec, &d, &[0; 8]), &[ev(EV_KEY, 42, 0), SYN]);
}

#[test]
fn keyboard_rollover_diff() {
    let d = ReportDescriptor::boot_keyboard();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[0, 0, 4, 5, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 1), ev(EV_KEY, 48, 1), SYN],
    );
    // a released, c pressed, b still held: release first, then press.
    check(
        decode(&mut dec, &d, &[0, 0, 5, 6, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 0), ev(EV_KEY, 46, 1), SYN],
    );
    // Six keys at once, array order does not matter.
    check(
        decode(&mut dec, &d, &[0, 0, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23]),
        &[
            ev(EV_KEY, 48, 0),
            ev(EV_KEY, 46, 0),
            ev(EV_KEY, 2, 1),
            ev(EV_KEY, 3, 1),
            ev(EV_KEY, 4, 1),
            ev(EV_KEY, 5, 1),
            ev(EV_KEY, 6, 1),
            ev(EV_KEY, 7, 1),
            SYN,
        ],
    );
    // Unplug: everything held is released.
    let mut got = [ev(9, 0, 0); 16];
    let mut i = 0;
    let n = dec.reset(&mut |e| {
        got[i] = e;
        i += 1;
    });
    assert_eq!(n, 7);
    assert!(got[..6].iter().all(|e| e.ev_type == EV_KEY && e.value == 0));
    assert_eq!(got[6], SYN);
    assert_eq!(dec.reset(&mut |_| panic!("nothing held")), 0);
}

#[test]
fn keyboard_modifiers_and_unmapped() {
    let d = ReportDescriptor::boot_keyboard();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[0x81, 0, 0, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 29, 1), ev(EV_KEY, 126, 1), SYN],
    );
    // Usage 0x82 has no Linux code: tracked but silent.
    check(
        decode(&mut dec, &d, &[0x81, 0, 0x65, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 127, 1), SYN],
    );
    check(
        decode(&mut dec, &d, &[0; 8]),
        &[
            ev(EV_KEY, 127, 0),
            ev(EV_KEY, 29, 0),
            ev(EV_KEY, 126, 0),
            SYN,
        ],
    );
}

#[test]
fn mouse_events() {
    let d = ReportDescriptor::parse(&QEMU_MOUSE_REPORT_DESC).unwrap();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[1, 5, 0xfb, 0]),
        &[
            ev(EV_KEY, 0x110, 1),
            ev(EV_REL, REL_X, 5),
            ev(EV_REL, REL_Y, -5),
            SYN,
        ],
    );
    // Button still held, no motion: nothing to report.
    check(decode(&mut dec, &d, &[1, 0, 0, 0]), &[]);
    check(
        decode(&mut dec, &d, &[0x1e, 0, 0, 0xff]),
        &[
            ev(EV_KEY, 0x110, 0),
            ev(EV_KEY, 0x111, 1),
            ev(EV_KEY, 0x112, 1),
            ev(EV_KEY, 0x113, 1),
            ev(EV_KEY, 0x114, 1),
            ev(EV_REL, REL_WHEEL, -1),
            SYN,
        ],
    );
    // Extra trailing bytes are fine; a short report is ignored.
    check(
        decode(&mut dec, &d, &[0, 0, 0, 3, 99]),
        &[
            ev(EV_KEY, 0x111, 0),
            ev(EV_KEY, 0x112, 0),
            ev(EV_KEY, 0x113, 0),
            ev(EV_KEY, 0x114, 0),
            ev(EV_REL, REL_WHEEL, 3),
            SYN,
        ],
    );
    check(decode(&mut dec, &d, &[1, 1, 1]), &[]);
    check(decode(&mut dec, &d, &[]), &[]);

    let b = ReportDescriptor::boot_mouse();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &b, &[2, 0x80, 0x7f]),
        &[
            ev(EV_KEY, 0x111, 1),
            ev(EV_REL, REL_X, -128),
            ev(EV_REL, REL_Y, 127),
            SYN,
        ],
    );
}

#[test]
fn wheel_and_pan_mouse() {
    let d = ReportDescriptor::parse(&WHEEL_MOUSE_REPORT_DESC).unwrap();
    let mut dec = Decoder::new();
    // x = -300 (0xfed4), y = 1000 (0x03e8), wheel -1, pan +2
    check(
        decode(&mut dec, &d, &[4, 0xd4, 0xfe, 0xe8, 0x03, 0xff, 2]),
        &[
            ev(EV_KEY, 0x112, 1),
            ev(EV_REL, REL_X, -300),
            ev(EV_REL, REL_Y, 1000),
            ev(EV_REL, REL_WHEEL, -1),
            ev(EV_REL, REL_HWHEEL, 2),
            SYN,
        ],
    );
}

#[test]
fn tablet_absolute() {
    let d = ReportDescriptor::parse(&QEMU_TABLET_REPORT_DESC).unwrap();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[1, 0xff, 0x7f, 0x00, 0x40, 0]),
        &[
            ev(EV_KEY, 0x110, 1),
            ev(EV_ABS, ABS_X, 0x7fff),
            ev(EV_ABS, ABS_Y, 0x4000),
            SYN,
        ],
    );
    // Absolute positions are reported every time, even when unchanged.
    check(
        decode(&mut dec, &d, &[1, 0xff, 0x7f, 0x00, 0x40, 1]),
        &[
            ev(EV_REL, REL_WHEEL, 1),
            ev(EV_ABS, ABS_X, 0x7fff),
            ev(EV_ABS, ABS_Y, 0x4000),
            SYN,
        ],
    );
    check(
        decode(&mut dec, &d, &[0, 0, 0, 0, 0, 0]),
        &[
            ev(EV_KEY, 0x110, 0),
            ev(EV_ABS, ABS_X, 0),
            ev(EV_ABS, ABS_Y, 0),
            SYN,
        ],
    );
    check(decode(&mut dec, &d, &[0, 0, 0, 0, 0]), &[]);
}

#[test]
fn report_id_routing() {
    let d = ReportDescriptor::parse(&KBD_IDS_REPORT_DESC).unwrap();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &d, &[1, 0, 0, 4, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 1), SYN],
    );
    // Consumer report: understood but not decoded; it must not release the held key.
    check(decode(&mut dec, &d, &[2, 0x01]), &[]);
    check(decode(&mut dec, &d, &[1, 0, 0, 4, 0, 0, 0, 0, 0]), &[]);
    // Unknown id, id 0, short keyboard report, empty report.
    check(decode(&mut dec, &d, &[3, 0, 0, 5, 0, 0, 0, 0, 0]), &[]);
    check(decode(&mut dec, &d, &[0, 0, 0, 5, 0, 0, 0, 0, 0]), &[]);
    check(decode(&mut dec, &d, &[1, 0, 0, 5]), &[]);
    check(decode(&mut dec, &d, &[]), &[]);
    check(
        decode(&mut dec, &d, &[1, 0, 0, 0, 0, 0, 0, 0, 0]),
        &[ev(EV_KEY, 30, 0), SYN],
    );
}

#[test]
fn signed_and_odd_sizes() {
    // Two 12-bit signed relative axes packed in 3 bytes.
    let d = [
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0xf8, 0x26, 0xff, 0x07, 0x75, 0x0c, 0x95,
        0x02, 0x81, 0x06,
    ];
    let desc = ReportDescriptor::parse(&d).unwrap();
    let mut dec = Decoder::new();
    // x = 0x7ff (2047), y = 0xfff -> -1: bytes ff 7f ff
    check(
        decode(&mut dec, &desc, &[0xff, 0xf7, 0xff]),
        &[ev(EV_REL, REL_X, 2047), ev(EV_REL, REL_Y, -1), SYN],
    );
    // 32-bit signed field.
    let w = [
        0x05, 0x01, 0x09, 0x30, 0x17, 0x00, 0x00, 0x00, 0x80, 0x27, 0xff, 0xff, 0xff, 0x7f, 0x75,
        0x20, 0x95, 0x01, 0x81, 0x06,
    ];
    let desc = ReportDescriptor::parse(&w).unwrap();
    check(
        decode(&mut Decoder::new(), &desc, &[0, 0, 0, 0x80]),
        &[ev(EV_REL, REL_X, i32::MIN), SYN],
    );
}

#[test]
fn nkro_bitmap_keyboard() {
    // Variable 1-bit keys, usages 4..=11 ('a'..'h'), the way NKRO keyboards report.
    let d = [
        0x05, 0x07, 0x19, 0x04, 0x29, 0x0b, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81,
        0x02,
    ];
    let desc = ReportDescriptor::parse(&d).unwrap();
    let mut dec = Decoder::new();
    check(
        decode(&mut dec, &desc, &[0b101]),
        &[ev(EV_KEY, 30, 1), ev(EV_KEY, 46, 1), SYN],
    );
    check(decode(&mut dec, &desc, &[0b100]), &[ev(EV_KEY, 30, 0), SYN]);
}

// ---- robustness ----------------------------------------------------------------------------

/// Decodes assorted reports against `d`, including every truncation, to prove totality.
fn exercise(d: &ReportDescriptor) {
    let mut report = [0u8; 20];
    for (i, b) in report.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(0x57) ^ 0xa5;
    }
    let mut dec = Decoder::new();
    for id in [0u8, 1, 2, 3, 0xff] {
        report[0] = id;
        for n in 0..=report.len() {
            dec.decode(d, &report[..n], &mut |_| {});
        }
    }
    dec.reset(&mut |_| {});
    let _ = (
        d.role(),
        d.abs_range(0),
        d.abs_range(1),
        d.max_input_report_len(),
        d.uses_report_ids(),
    );
}

#[test]
fn report_descriptor_never_panics() {
    for desc in REPORT_DESCS {
        for n in 0..=desc.len() {
            if let Ok(d) = ReportDescriptor::parse(&desc[..n]) {
                exercise(&d);
            }
        }
        let mut m = [0u8; 80];
        let m = &mut m[..desc.len()];
        for pos in 0..desc.len() {
            m.copy_from_slice(desc);
            for v in 0..=255u8 {
                m[pos] = v;
                if let Ok(d) = ReportDescriptor::parse(m) {
                    exercise(&d);
                }
            }
        }
    }
}

#[test]
fn reports_never_panic() {
    for desc in REPORT_DESCS {
        let d = ReportDescriptor::parse(desc).unwrap();
        let mut report = [0u8; 16];
        for pos in 0..report.len() {
            for v in [0u8, 1, 2, 3, 0x7f, 0x80, 0xff] {
                report.fill(0);
                report[pos] = v;
                let mut dec = Decoder::new();
                for n in 0..=report.len() {
                    dec.decode(&d, &report[..n], &mut |_| {});
                }
            }
        }
    }
}

#[test]
fn descriptors_never_panic() {
    fn sweep(sample: &[u8], f: impl Fn(&[u8])) {
        for n in 0..=sample.len() {
            f(&sample[..n]);
        }
        let mut m = [0u8; 40];
        let m = &mut m[..sample.len()];
        for pos in 0..sample.len() {
            m.copy_from_slice(sample);
            for v in 0..=255u8 {
                m[pos] = v;
                f(m);
            }
        }
    }
    sweep(&QEMU_KBD_DEVICE, |b| {
        let _ = DeviceDescriptor::parse(b);
        let _ = DeviceDescriptor::max_packet0(b);
    });
    for cfg in [&QEMU_KBD_CONFIG, &QEMU_MOUSE_CONFIG, &QEMU_TABLET_CONFIG] {
        sweep(cfg, |b| {
            let _ = Configuration::total_length(b);
            let _ = Configuration::parse(b);
        });
    }
    sweep(&QEMU_HUB_DESC, |b| {
        if let Ok(h) = HubDescriptor::parse(b) {
            let _ = h.tt_think_time_bits();
        }
    });
    sweep(&[1, 2, 3, 4], |b| {
        let _ = PortStatus::parse(b);
    });
}

#[test]
fn ss_hub_descriptor_and_port_status() {
    use crate::desc::{LinkState, SsHubDescriptor, SsPortStatus};
    // A 4-port SuperSpeed hub (a VIA VL817's, as USB 3.2 10.15.2.1 lays it out).
    let d: [u8; 12] = [12, 0x2a, 4, 0x09, 0x00, 50, 0, 0, 0, 0, 0b0000_0100, 0];
    let h = SsHubDescriptor::parse(&d).unwrap();
    assert_eq!(
        (h.ports, h.characteristics, h.power_on_to_good_2ms, h.removable),
        (4, 0x0009, 50, 0b100)
    );
    assert_eq!(SsHubDescriptor::parse(&d[..11]), Err(DescError::Short));
    let mut bad = d;
    bad[1] = 0x29;
    assert_eq!(SsHubDescriptor::parse(&bad), Err(DescError::BadType));
    bad = d;
    bad[2] = 16;
    assert!(SsHubDescriptor::parse(&bad).is_err());

    // Connected, enabled, U0, powered; connection change.
    let s = SsPortStatus::parse(&[0x03, 0x02, 0x01, 0x00]).unwrap();
    assert!(s.connected() && s.enabled() && s.powered() && !s.resetting());
    assert_eq!(s.link_state(), LinkState::U0);
    assert!(s.connection_changed() && !s.reset_changed());
    // Nothing attached: RxDetect (5 << 5 = 0xa0), powered.
    let s = SsPortStatus::parse(&[0xa0, 0x02, 0, 0]).unwrap();
    assert_eq!(s.link_state(), LinkState::RxDetect);
    assert!(!s.connected() && !s.needs_warm_reset());
    // SS.Inactive (6 << 5 = 0xc0) needs a warm reset; warm reset and link changes.
    let s = SsPortStatus::parse(&[0xc1, 0x02, 0x60, 0x00]).unwrap();
    assert!(s.needs_warm_reset());
    assert!(s.warm_reset_changed() && s.link_state_changed() && !s.config_error_changed());
    // Setup packets.
    assert_eq!(
        crate::setup::Setup::set_hub_depth(1).to_bytes(),
        [0x20, 12, 1, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        crate::setup::Setup::ss_hub_descriptor().to_bytes(),
        [0xa0, 6, 0, 0x2a, 0, 0, 12, 0]
    );
}
