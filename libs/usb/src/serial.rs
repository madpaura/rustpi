//! USB serial adapters: which chip a device is, and the numbers each chip wants (baud
//! divisors, line settings, packet framing). The kernel's `drivers/usb/serial.rs` moves the
//! bytes; this is the part that can be wrong in quiet ways, so it is tested here.
//!
//! * **FTDI** (FT232R, FT2232, FT4232, FT232H, FT-X): vendor requests; every bulk-IN packet
//!   starts with two status bytes (modem, line) that are not data. Baud: a divisor of 3 MHz
//!   with a fraction in eighths (Linux's `ftdi_232bm_baud_base_to_divisor`).
//! * **Silicon Labs CP210x**: vendor interface requests; the baud rate is sent as is.
//! * **WCH CH340/CH341**: vendor requests writing register pairs; baud from a prescaler and a
//!   divisor of 48 MHz (Linux's `ch341_get_divisor`).
//! * **CDC-ACM** (Arduino Uno/Leonardo/Mega, Raspberry Pi Pico, most microcontroller boards):
//!   the standard class: `SET_LINE_CODING` (7 bytes), `SET_CONTROL_LINE_STATE`.

use crate::desc::Configuration;

/// A supported chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ftdi,
    Cp210x,
    Ch34x,
    /// CDC-ACM: the communication interface's number (class requests go to it).
    Acm { comm: u8 },
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Ftdi => "FTDI",
            Kind::Cp210x => "Silicon Labs CP210x",
            Kind::Ch34x => "WCH CH340/CH341",
            Kind::Acm { .. } => "CDC-ACM",
        }
    }
}

/// Which chip `vendor:product` with configuration `cfg` is, if a serial adapter.
pub fn identify(vendor: u16, product: u16, cfg: &Configuration) -> Option<Kind> {
    match (vendor, product) {
        (0x0403, 0x6001 | 0x6010 | 0x6011 | 0x6014 | 0x6015) => return Some(Kind::Ftdi),
        (0x10c4, 0xea60 | 0xea70 | 0xea71) => return Some(Kind::Cp210x),
        (0x1a86, 0x7523 | 0x5523 | 0x7522) => return Some(Kind::Ch34x),
        _ => {}
    }
    // CDC-ACM: a communication interface (class 2, subclass 2: abstract control model) and a
    // data interface (class 10) with the bulk pipes.
    let ifs = || cfg.interfaces.iter().flatten();
    let comm = ifs().find(|i| i.class == 2 && i.subclass == 2)?;
    ifs().find(|i| i.class == 0x0a)?;
    Some(Kind::Acm { comm: comm.number })
}

/// FTDI vendor requests (host to device, `bmRequestType` 0x40).
pub mod ftdi {
    pub const RESET: u8 = 0;
    pub const MODEM_CTRL: u8 = 1;
    pub const SET_FLOW_CTRL: u8 = 2;
    pub const SET_BAUD_RATE: u8 = 3;
    pub const SET_DATA: u8 = 4;
    pub const SET_LATENCY_TIMER: u8 = 9;
    /// `MODEM_CTRL` value: DTR and RTS on (each with its "change" bit).
    pub const DTR_RTS_ON: u16 = 0x0303;
    /// `SET_DATA` value: 8 data bits, no parity, one stop bit.
    pub const DATA_8N1: u16 = 8;
    /// The chips' baud clock (232BM-style: FT232R, FT2232, FT-X; the H chips in their
    /// compatible mode).
    const BASE: u32 = 48_000_000;

    /// (`wValue`, `wIndex` high bits, actual baud) for `baud`: a divisor of 3 MHz in eighths,
    /// the fraction coded in bits 14..16 (and 17 in the index).
    pub fn divisor(baud: u32) -> (u16, u16, u32) {
        const FRAC: [u32; 8] = [0, 3, 2, 4, 1, 5, 6, 7];
        let baud = baud.max(1);
        // Eighths of the divisor, rounded to the closest.
        let d3 = ((BASE + baud) / (2 * baud)).max(8);
        let mut div = (d3 >> 3) | (FRAC[(d3 & 7) as usize] << 14);
        // The two highest rates have codes of their own.
        if div == 1 {
            div = 0; // 3 Mbaud
        } else if div == 0x4001 {
            div = 1; // 2 Mbaud
        }
        let actual = BASE / (2 * d3);
        ((div & 0xffff) as u16, (div >> 16) as u16, actual)
    }

    /// Removes the two status bytes at the start of every `max_packet`-byte packet of a
    /// bulk-IN transfer, in place; returns the data's length.
    pub fn strip_status(buf: &mut [u8], max_packet: usize) -> usize {
        let mp = max_packet.max(3);
        let mut out = 0;
        let mut at = 0;
        while at < buf.len() {
            let end = (at + mp).min(buf.len());
            let data = at + 2.min(end - at);
            buf.copy_within(data..end, out);
            out += end - data;
            at = end;
        }
        out
    }
}

/// CP210x vendor interface requests (`bmRequestType` 0x41, `wIndex` = interface).
pub mod cp210x {
    pub const IFC_ENABLE: u8 = 0x00;
    pub const SET_LINE_CTL: u8 = 0x03;
    pub const SET_MHS: u8 = 0x07;
    pub const SET_BAUDRATE: u8 = 0x1e;
    /// `SET_LINE_CTL`: 8 data bits (bits 8..16), no parity, one stop bit.
    pub const LINE_8N1: u16 = 0x0800;
    /// `SET_MHS`: DTR and RTS on, with their mask bits.
    pub const DTR_RTS_ON: u16 = 0x0303;
}

/// CH340/CH341 vendor requests (`bmRequestType` 0x40).
pub mod ch34x {
    pub const SERIAL_INIT: u8 = 0xa1;
    pub const WRITE_REG: u8 = 0x9a;
    pub const MODEM_CTRL: u8 = 0xa4;
    /// Register pairs written by `WRITE_REG` (`wValue`): prescaler/divisor, line control.
    pub const REG_BAUD: u16 = 0x1312;
    pub const REG_LCR: u16 = 0x2518;
    /// Line control: receiver and transmitter on, 8 data bits, no parity, one stop bit.
    pub const LCR_8N1: u16 = 0xc3;
    /// `MODEM_CTRL` value (active low): DTR (bit 5) and RTS (bit 6) on.
    pub const DTR_RTS_ON: u16 = !(0x20u16 | 0x40);

    const CLK: u32 = 48_000_000;

    /// The `REG_BAUD` value for `baud` and the baud it gives (Linux's `ch341_get_divisor`,
    /// bit 7 set: send what arrives without waiting for a full packet). `None`: outside
    /// 46..=3_000_000.
    pub fn divisor(baud: u32) -> Option<(u16, u32)> {
        let clk_div = |ps: i32, fact: i32| 1u32 << (12 - 3 * ps - fact);
        let min_rate = |ps: i32| CLK / (clk_div(ps, 1) * 512);
        if !(46..=3_000_000).contains(&baud) {
            return None;
        }
        // The highest base clock (fact 1) whose divisor stays under 512.
        let mut fact = 1;
        let mut ps = 3;
        while ps >= 0 && baud <= min_rate(ps) {
            ps -= 1;
        }
        if ps < 0 {
            return None;
        }
        let mut cd = clk_div(ps, fact);
        let mut div = CLK / (cd * baud);
        if !(9..=255).contains(&div) {
            div /= 2;
            cd *= 2;
            fact = 0;
        }
        if div < 2 {
            return None;
        }
        // The next divisor when it lands closer (in sixteenths, for low rates).
        if 16 * CLK / (cd * div) - 16 * baud >= 16 * baud - 16 * CLK / (cd * (div + 1)) {
            div += 1;
        }
        // A lower base clock with an even divisor: more tolerant receiving.
        if fact == 1 && div.is_multiple_of(2) {
            div /= 2;
            fact = 0;
            cd *= 2;
        }
        let v = ((0x100 - div) << 8) | ((fact as u32) << 2) | ps as u32 | 0x80;
        Some((v as u16, CLK / (cd * div)))
    }
}

/// CDC-ACM class requests (`bmRequestType` 0x21, `wIndex` = the communication interface).
pub mod acm {
    pub const SET_LINE_CODING: u8 = 0x20;
    pub const SET_CONTROL_LINE_STATE: u8 = 0x22;
    /// `SET_CONTROL_LINE_STATE`: DTR and RTS on (an Arduino resets on DTR rising).
    pub const DTR_RTS_ON: u16 = 3;

    /// `SET_LINE_CODING`'s data: the rate, one stop bit, no parity, 8 data bits.
    pub fn line_coding(baud: u32) -> [u8; 7] {
        let b = baud.to_le_bytes();
        [b[0], b[1], b[2], b[3], 0, 0, 8]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::{Configuration, Endpoint, Interface, TransferType};

    fn iface(number: u8, class: u8, subclass: u8) -> Option<Interface> {
        Some(Interface {
            number,
            alternate: 0,
            class,
            subclass,
            protocol: 0,
            endpoints: [None; 4],
            hid_report_len: None,
        })
    }

    fn cfg(ifs: &[Option<Interface>]) -> Configuration {
        let mut c = Configuration { value: 1, total_length: 0, attributes: 0x80, max_power_2ma: 50, interfaces: [None; 8] };
        for (k, i) in ifs.iter().enumerate() {
            c.interfaces[k] = *i;
        }
        c
    }

    #[test]
    fn identifies_chips_and_classes() {
        let vendor_only = cfg(&[iface(0, 0xff, 0xff)]);
        assert_eq!(identify(0x0403, 0x6001, &vendor_only), Some(Kind::Ftdi));
        assert_eq!(identify(0x10c4, 0xea60, &vendor_only), Some(Kind::Cp210x));
        assert_eq!(identify(0x1a86, 0x7523, &vendor_only), Some(Kind::Ch34x));
        assert_eq!(identify(0x1234, 0x5678, &vendor_only), None);
        // An Arduino Uno R3 (16U2): CDC-ACM on interfaces 0 (comm) and 1 (data).
        let uno = cfg(&[iface(0, 2, 2), iface(1, 0x0a, 0)]);
        assert_eq!(identify(0x2341, 0x0043, &uno), Some(Kind::Acm { comm: 0 }));
        // A keyboard is not one; nor a comm interface without its data interface.
        assert_eq!(identify(0x046d, 0xc31c, &cfg(&[iface(0, 3, 1)])), None);
        assert_eq!(identify(1, 2, &cfg(&[iface(0, 2, 2)])), None);
        let _ = Endpoint { address: 0x81, transfer: TransferType::Bulk, max_packet: 64, interval: 0, extra_transactions: 0, companion: None };
    }

    #[test]
    fn ftdi_divisors_match_linux() {
        // (baud, wValue, index, actual) as Linux's ftdi_sio computes them for a FT232R.
        assert_eq!(ftdi::divisor(9600), (0x4138, 0, 9600));
        assert_eq!(ftdi::divisor(115_200), (0x001a, 0, 115_384));
        assert_eq!(ftdi::divisor(57_600), (0xc034, 0, 57_553));
        assert_eq!(ftdi::divisor(1_000_000), (0x0003, 0, 1_000_000));
        assert_eq!(ftdi::divisor(2_000_000).0, 1);
        assert_eq!(ftdi::divisor(3_000_000).0, 0);
        // 300 baud: a divisor of 10000 fits in 14 bits.
        assert_eq!(ftdi::divisor(300), (0x2710, 0, 300));
    }

    #[test]
    fn ftdi_status_bytes_are_removed() {
        // Two 64-byte packets and a short one: 62 + 62 + 3 data bytes.
        let mut buf = [0u8; 64 + 64 + 5];
        let mut n = 0u8;
        for (k, b) in buf.iter_mut().enumerate() {
            if k % 64 < 2 {
                *b = 0xff; // status
            } else {
                *b = n;
                n += 1;
            }
        }
        let len = ftdi::strip_status(&mut buf, 64);
        assert_eq!(len, 62 + 62 + 3);
        assert!(buf[..len].iter().enumerate().all(|(i, &b)| b == i as u8));
        // A status-only packet (the latency timer's): no data.
        let mut s = [0x01, 0x60];
        assert_eq!(ftdi::strip_status(&mut s, 64), 0);
        assert_eq!(ftdi::strip_status(&mut [], 64), 0);
        assert_eq!(ftdi::strip_status(&mut [7], 64), 0);
    }

    #[test]
    fn ch34x_divisors_match_linux() {
        // Values from Linux's ch341 (with bit 7) and the rate each gives.
        assert_eq!(ch34x::divisor(9600), Some((0xb282, 9615)));
        assert_eq!(ch34x::divisor(115_200), Some((0xcc83, 115_384)));
        assert_eq!(ch34x::divisor(2400), Some((0xd981, 2403)));
        assert_eq!(ch34x::divisor(45), None);
        assert_eq!(ch34x::divisor(3_000_001), None);
        // Up to 460800 baud every rate is within 3 %; above, the chip's steps are coarse (as
        // with Linux), but the usual fast rates are exact or nearly.
        for baud in (50..=460_800).step_by(97) {
            let (_, actual) = ch34x::divisor(baud).unwrap();
            let err = (actual as i64 - baud as i64).unsigned_abs() * 100 / baud as u64;
            assert!(err <= 3, "{baud} -> {actual}");
        }
        for (baud, actual) in [(921_600, 923_076), (1_000_000, 1_000_000), (2_000_000, 2_000_000), (3_000_000, 3_000_000)] {
            assert_eq!(ch34x::divisor(baud).map(|d| d.1), Some(actual));
        }
    }

    #[test]
    fn acm_line_coding() {
        assert_eq!(acm::line_coding(115_200), [0x00, 0xc2, 0x01, 0x00, 0, 0, 8]);
    }
}
