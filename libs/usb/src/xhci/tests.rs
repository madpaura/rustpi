//! Host tests for the xHCI layouts. Every expected word is derived by hand from the bit
//! positions in the xHCI 1.2 tables named next to it; the derivation is in the comment.

extern crate std;

use std::vec::Vec;

use super::calc::*;
use super::context::*;
use super::event::*;
use super::extcap::*;
use super::port::{self, LinkState, PortSc, PortSpeed, SpeedClass};
use super::regs::*;
use super::ring::*;
use super::trb::{Trb, Trt, flag, ty};
use crate::desc::{Endpoint, SsEndpointCompanion, TransferType};
use crate::setup::{Setup, desc_type};

/// xorshift32: deterministic pseudo-random input for the property loops.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
}

// ---- registers (5.3 .. 5.6) ---------------------------------------------------------------

#[test]
fn capability_registers() {
    // 0x00: CAPLENGTH 0x40 (bits 0..7), HCIVERSION 0x0110 (bits 16..31).
    // 0x04: MaxSlots 64 (0..7), MaxIntrs 16 (8..18), MaxPorts 8 (24..31):
    //       0x08 << 24 | 16 << 8 | 64 = 0x0800_1040.
    // 0x08: IST 0x9 (bits 0..3: frames flag + 1), ERST Max 4 (4..7) = 0x40,
    //       Max Scratchpad Bufs Hi 1 (21..25) = 0x0020_0000, SPR (26) = 0x0400_0000,
    //       Max Scratchpad Bufs Lo 3 (27..31) = 0x1800_0000: total 0x1c20_0049.
    //       Scratchpad count = Hi << 5 | Lo = 32 + 3 = 35.
    // 0x0c: U1 latency 0x0a (0..7), U2 latency 0x07ff (16..31) = 0x07ff_000a.
    // 0x10: xECP 0x20 dwords (16..31), MaxPSASize 7 (12..15), AC64|CSZ|PPC = 1|4|8:
    //       0x0020_700d.
    // 0x14: DBOFF 0x2000 with RsvdZ bits 0..1 set by a sloppy model: 0x2003.
    // 0x18: RTSOFF 0x1000 with bits 0..4 set: 0x101f.
    // 0x1c: HCCPARAMS2 LEC (4) | CIC (5) = 0x30.
    let r = [
        0x0110_0040,
        0x0800_1040,
        0x1c20_0049,
        0x07ff_000a,
        0x0020_700d,
        0x2003,
        0x101f,
        0x30,
    ];
    let c = Capabilities::parse(&r);
    assert_eq!(c.cap_length, 0x40);
    assert_eq!(c.operational_offset(), 0x40);
    assert_eq!(c.hci_version, 0x0110);
    assert_eq!((c.max_slots, c.max_interrupters, c.max_ports), (64, 16, 8));
    assert_eq!(c.ist, 9);
    assert_eq!(c.ist_microframes(), 8);
    assert_eq!(c.erst_max, 4);
    assert_eq!(c.erst_max_entries(), 16);
    assert_eq!(c.scratchpad_buffers, 35);
    assert!(c.scratchpad_restore);
    assert_eq!((c.u1_exit_latency, c.u2_exit_latency), (0x0a, 0x07ff));
    assert!(c.ac64());
    assert!(c.port_power_control());
    assert_eq!(c.context_size(), ContextSize::Bytes64);
    assert_eq!(c.max_psa_size(), 7);
    assert_eq!(c.ext_caps_offset(), Some(0x80));
    assert_eq!((c.doorbell_offset, c.runtime_offset), (0x2000, 0x1000));
    assert!(c.large_esit());
    assert_eq!(c.hccparams2 & hcc2::CIC, hcc2::CIC);

    // QEMU's qemu-xhci: HCSPARAMS2 0x0000000f (IST bit 3 + 7: 7 frames = 56 microframes, no
    // scratchpad), HCCPARAMS1 with AC64 only and no xECP gives 32-byte contexts.
    let q = Capabilities::parse(&[0x0100_0040, 0x0800_1040, 0xf, 0, 0x1, 0x2000, 0x1000, 0]);
    assert_eq!(q.ist_microframes(), 56);
    assert_eq!(q.scratchpad_buffers, 0);
    assert!(!q.scratchpad_restore);
    assert_eq!(q.context_size(), ContextSize::Bytes32);
    assert_eq!(q.ext_caps_offset(), None);
    assert!(!q.port_power_control());

    // Scratchpad split field, every combination: Hi is bits 21..25, Lo bits 27..31, and
    // bit 26 (SPR) never leaks into the count.
    for hi in 0..32u32 {
        for lo in 0..32u32 {
            let c = Capabilities::parse(&[0, 0, hi << 21 | lo << 27 | 1 << 26, 0, 0, 0, 0, 0]);
            assert_eq!(u32::from(c.scratchpad_buffers), hi * 32 + lo);
        }
    }
}

#[test]
fn operational_registers() {
    // 5.4, Table 5-18.
    assert_eq!(
        (op::USBCMD, op::USBSTS, op::PAGESIZE, op::DNCTRL),
        (0, 4, 8, 0x14)
    );
    assert_eq!((op::CRCR, op::DCBAAP, op::CONFIG), (0x18, 0x30, 0x38));
    // Port n's register set at 0x400 + 0x10 * (n - 1).
    assert_eq!(port_offset(0), None);
    assert_eq!(port_offset(1), Some(0x400));
    assert_eq!(port_offset(8), Some(0x470));
    assert_eq!(port_offset(255), Some(0x400 + 254 * 0x10));
    // USBCMD 5.4.1: R/S bit 0, HCRST 1, INTE 2, HSEE 3.
    assert_eq!(
        usbcmd::RS | usbcmd::HCRST | usbcmd::INTE | usbcmd::HSEE,
        0xf
    );
    assert_eq!(usbcmd::EWE, 0x400);
    // USBSTS 5.4.2: HCH 0, HSE 2, EINT 3, PCD 4, CNR 11; RW1C = HSE|EINT|PCD|SRE = 0x41c.
    assert_eq!(usbsts::RW1C, 0x41c);
    assert_eq!(usbsts::CNR, 0x800);
    // Acknowledging EINT|PCD read alongside HCH and CNR writes only the RW1C bits.
    assert_eq!(
        usbsts_ack(usbsts::HCH | usbsts::EINT | usbsts::PCD | usbsts::CNR),
        0x18
    );
    // PAGESIZE 5.4.3: bit 0 = 4 KiB; the smallest set bit wins.
    assert_eq!(page_size(1), Some(4096));
    assert_eq!(page_size(0b110), Some(8192));
    assert_eq!(page_size(0x8000), Some(1 << 27));
    assert_eq!(page_size(0xffff_0000), None);
    // CRCR 5.4.5: pointer bits 6..63, RCS bit 0.
    assert_eq!(crcr(0x1_2345_6780, true), 0x1_2345_6781);
    assert_eq!(crcr(0x1_2345_67bf, false), 0x1_2345_6780);
    assert_eq!(crcr::CRR, 8);
    assert_eq!(dcbaap(0xdead_beef_0000_107f), 0xdead_beef_0000_1040);
    // CONFIG 5.4.7: MaxSlotsEn bits 0..7, the rest preserved.
    assert_eq!(config(0x0000_0310, 64), 0x0000_0340);
}

#[test]
fn runtime_and_doorbells() {
    // 5.5.2: interrupter n at 0x20 + 32 n; IMAN 0, IMOD 4, ERSTSZ 8, ERSTBA 0x10, ERDP 0x18.
    assert_eq!(interrupter_offset(0), 0x20);
    assert_eq!(interrupter_offset(3), 0x80);
    assert_eq!(
        (rt::IMAN, rt::IMOD, rt::ERSTSZ, rt::ERSTBA, rt::ERDP),
        (0, 4, 8, 0x10, 0x18)
    );
    // IMAN: IP bit 0 (RW1C), IE bit 1. Acknowledging keeps IE as asked.
    assert_eq!(iman_ack(true), 3);
    assert_eq!(iman_ack(false), 1);
    // IMOD: interval bits 0..15 (250 ns units: 4000 = 1 ms), counter 16..31.
    assert_eq!(imod(4000, 0), 4000);
    assert_eq!(imod(0x10, 0x20), 0x0020_0010);
    // ERSTSZ bits 0..15, RsvdP high half kept.
    assert_eq!(erstsz(0xabcd_0000, 1), 0xabcd_0001);
    // ERSTBA bits 6..63, RsvdP 0..5 kept.
    assert_eq!(erstba(0x15, 0x8000_1040), 0x8000_1055);
    // ERDP: DESI bits 0..2, EHB bit 3 (written 1 to clear it), pointer 4..63.
    assert_eq!(erdp(0x8000_0030, 0), 0x8000_0038);
    assert_eq!(erdp(0x8000_003f, 9), 0x8000_0039);
    // ERST entry (6.5): address lo/hi (64-byte aligned), size in dword 2 bits 0..15.
    assert_eq!(erst_entry(0x1_8000_0040, 256), [0x8000_0040, 0x1, 0x100, 0]);
    // Doorbells (5.6): register n at DBOFF + 4n; target bits 0..7, stream bits 16..31.
    assert_eq!(doorbell_offset(0), 0);
    assert_eq!(doorbell_offset(5), 20);
    assert_eq!(doorbell_command(), 0);
    assert_eq!(doorbell_endpoint(1, 0), 1);
    assert_eq!(doorbell_endpoint(3, 7), 0x0007_0003);
}

// ---- PORTSC (5.4.8) -----------------------------------------------------------------------

#[test]
fn portsc_fields() {
    // A high-speed device after reset: CCS (0), PED (1), PP (9), speed 3 (10..13 = 0xc00),
    // CSC (17 = 0x2_0000), PRC (21 = 0x20_0000): 0x0022_0e03.
    let v = 0x0022_0e03;
    let p = PortSc(v);
    assert!(p.connected() && p.enabled() && p.powered());
    assert!(!p.over_current() && !p.resetting());
    assert_eq!(p.speed(), PortSpeed::HIGH);
    assert_eq!(p.speed().class(), Some(SpeedClass::High));
    assert_eq!(p.link_state(), Some(LinkState::U0));
    assert_eq!(p.changes(), port::CSC | port::PRC);
    assert!(p.connect_changed() && p.reset_changed());
    assert!(!p.enable_changed() && !p.link_state_changed());
    // A SuperSpeed port in U3 (PLS 3: 3 << 5 = 0x60) with PLC (22) and speed 4 (0x1000):
    // 0x0040_1263 (CCS, PED, PP, speed 4, PLS 3, PLC).
    let s = PortSc(0x0040_1263);
    assert_eq!(s.link_state(), Some(LinkState::U3));
    assert_eq!(s.speed(), PortSpeed::SUPER);
    assert!(s.link_state_changed());
    // DR (30) set = not removable; CAS (24).
    assert!(!PortSc(1 << 30).removable());
    assert!(PortSc(0).removable());
    assert!(PortSc(1 << 24).cold_attach());
    assert_eq!(PortSc(12 << 5).link_state(), None);
}

#[test]
fn portsc_writes() {
    let v = 0x0022_0e03;
    // Nothing kept but PP: PED (RW1C, would disable the port), PR, the change bits and the
    // read-only status are all written 0.
    assert_eq!(port::neutral(v), 0x200);
    // Acknowledge only CSC: PRC must survive for the reset handler.
    assert_eq!(port::ack(v, port::CSC), 0x0002_0200);
    assert_eq!(port::ack_all(v), 0x0022_0200);
    // Reset: PP | PR (bit 4).
    assert_eq!(port::reset(v), 0x210);
    assert_eq!(port::warm_reset(v), 0x8000_0200);
    assert_eq!(port::power_on(0), 0x200);
    assert_eq!(port::power_off(v), 0);
    assert_eq!(port::disable(v), 0x202);
    // Resume a U3 port: PLS 0 with LWS (16) = PP | 0x1_0000, and the PLC that was pending is
    // not acknowledged by the same write.
    assert_eq!(
        port::set_link_state(0x0040_1263, LinkState::U0),
        0x0001_0200
    );
    // U3: 3 << 5 = 0x60.
    assert_eq!(port::set_link_state(0x200, LinkState::U3), 0x0001_0260);
    // Port indicator (14..15) and wake enables (25..27) are RWS: preserved.
    let w = 0x0e00_c200 | port::CSC | port::PED;
    assert_eq!(port::neutral(w), 0x0e00_c200);
    assert_eq!(port::set_wake(w, true, false, false), 0x0200_c200);

    // Property: for any value read, every helper keeps the RWS bits, never writes a RW1C/RW1S
    // bit it was not asked for, and never writes LWS except for a link state change.
    let mut rng = Rng(0x1234_5678);
    for _ in 0..20_000 {
        let r = rng.next();
        let keep = r & port::PRESERVE_MASK;
        let changes = rng.next() & port::CHANGE_MASK;
        let forbidden = port::PED | port::PR | port::WPR | port::LWS | port::CHANGE_MASK;
        assert_eq!(port::neutral(r), keep);
        assert_eq!(port::ack(r, changes) & forbidden, changes);
        assert_eq!(port::ack(r, changes) & !forbidden, keep);
        assert_eq!(port::ack_all(r), keep | (r & port::CHANGE_MASK));
        assert_eq!(port::reset(r), keep | port::PR);
        assert_eq!(port::warm_reset(r), keep | port::WPR);
        assert_eq!(port::disable(r), keep | port::PED);
        assert_eq!(port::power_on(r), keep | port::PP);
        assert_eq!(port::power_off(r), keep & !port::PP);
        let l = port::set_link_state(r, LinkState::U0);
        assert_eq!(l & forbidden, port::LWS);
        assert_eq!(l & port::PLS_MASK, 0);
    }
}

#[test]
fn port_speeds() {
    // Table 7-13 default PSIVs: 1 full, 2 low, 3 high, 4 SS Gen1x1, 5..7 SSP.
    assert_eq!(PortSpeed(1).class(), Some(SpeedClass::Full));
    assert_eq!(PortSpeed(2).class(), Some(SpeedClass::Low));
    assert_eq!(PortSpeed(3).class(), Some(SpeedClass::High));
    for id in 4..=7 {
        assert_eq!(PortSpeed(id).class(), Some(SpeedClass::Super));
    }
    assert_eq!(PortSpeed(0).class(), None);
    assert_eq!(PortSpeed(8).class(), None);
    assert_eq!(SpeedClass::Low.default_max_packet0(), 8);
    assert_eq!(SpeedClass::Full.default_max_packet0(), 64);
    assert_eq!(SpeedClass::High.default_max_packet0(), 64);
    assert_eq!(SpeedClass::Super.default_max_packet0(), 512);
    // SuperSpeed bMaxPacketSize0 = 9 means 2^9.
    assert_eq!(SpeedClass::Super.max_packet0(9), 512);
    assert_eq!(SpeedClass::Full.max_packet0(8), 8);
    assert_eq!(SpeedClass::Super.max_packet0(200), 512);
}

// ---- extended capabilities (7) ------------------------------------------------------------

/// An MMIO image with three capabilities from byte 0x80: Legacy Support (BIOS owned), a USB 2
/// protocol on ports 1..4 with high-speed-only set, and a USB 3.0 protocol on ports 5..8.
fn caps_image() -> [u32; 0x40] {
    let mut m = [0u32; 0x40];
    // ID 1, next 4 dwords (bits 8..15), BIOS owned (16): 0x0001_0401.
    m[0x20] = 0x0001_0401;
    m[0x21] = 0xe000_0011;
    // ID 2, next 4, minor 0x00 (16..23), major 0x02 (24..31): 0x0200_0402.
    m[0x24] = 0x0200_0402;
    // "USB " little-endian: 'U' 0x55, 'S' 0x53, 'B' 0x42, ' ' 0x20.
    m[0x25] = 0x2042_5355;
    // Port offset 1, count 4 (8..15), HSO = protocol-defined bit 1 = dword bit 17.
    m[0x26] = 0x0002_0401;
    m[0x27] = 0;
    // ID 2, last (next 0), USB 3.0.
    m[0x28] = 0x0300_0002;
    m[0x29] = 0x2042_5355;
    m[0x2a] = 0x0000_0405;
    m[0x2b] = 0;
    m
}

#[test]
fn extended_capability_walk() {
    let m = caps_image();
    let read = |off: usize| m[off / 4];
    let caps: Vec<ExtCap> = ExtCaps::new(Some(0x80), 0x100, read).collect();
    assert_eq!(caps.len(), 3);
    assert_eq!(
        caps.iter().map(|c| (c.offset, c.id)).collect::<Vec<_>>(),
        [(0x80, 1), (0x90, 2), (0xa0, 2)]
    );

    let legsup = caps[0].header;
    assert!(legacy::bios_owned(legsup));
    assert!(!legacy::os_owned(legsup));
    // OS owned is bit 24.
    assert_eq!(legacy::request_ownership(legsup), 0x0101_0401);
    // USBLEGCTLSTS 0xe01f_e011: enables 0, 4, 13, 14, 15 set, RW1C events 29..31 set, RsvdP
    // bits 17..19 set, RO event bits 16 and 20 set. Disabling keeps RsvdP (0x000e_0000), zeroes
    // the enables and RO bits and writes 1 to the events: 0xe00e_0000.
    assert_eq!(legacy::disable_smis(0xe01f_e011), 0xe00e_0000);

    let mut usb2 = None;
    let mut usb3 = None;
    for c in &caps {
        if c.id == id::SUPPORTED_PROTOCOL {
            let d = [
                m[c.offset / 4],
                m[c.offset / 4 + 1],
                m[c.offset / 4 + 2],
                m[c.offset / 4 + 3],
            ];
            let p = SupportedProtocol::parse(&d).unwrap();
            if p.is_usb2() {
                usb2 = Some(p);
            } else if p.is_usb3() {
                usb3 = Some(p);
            }
        }
    }
    let (usb2, usb3) = (usb2.unwrap(), usb3.unwrap());
    assert_eq!((usb2.major, usb2.minor, usb2.slot_type), (2, 0, 0));
    assert_eq!((usb2.port_offset, usb2.port_count), (1, 4));
    assert!(usb2.high_speed_only());
    assert!(!usb3.high_speed_only());
    for port in 0..=10u8 {
        assert_eq!(usb2.contains_port(port), (1..=4).contains(&port), "{port}");
        assert_eq!(usb3.contains_port(port), (5..=8).contains(&port), "{port}");
    }
    // Default speed mapping without PSIs.
    assert_eq!(usb3.speed_class(&[], 4), Some(SpeedClass::Super));
    assert_eq!(usb2.speed_class(&[], 2), Some(SpeedClass::Low));

    // The walk stops at the window limit and at a missing list.
    assert_eq!(ExtCaps::new(Some(0x80), 0x90, read).count(), 1);
    assert_eq!(ExtCaps::new(None, 0x100, read).count(), 0);
    assert_eq!(ExtCaps::new(Some(0xfe), 0x100, read).count(), 0);
    // A next pointer of 255 dwords leaves a small window immediately.
    let wild = |_| 0x0000_ff02u32;
    assert_eq!(ExtCaps::new(Some(0x80), 0x1000, wild).count(), 4);
    // An endless chain inside a huge window is cut at 256 entries.
    let chain = |_| 0x0000_0102u32;
    assert_eq!(ExtCaps::new(Some(0), usize::MAX, chain).count(), 256);
    // Wrong ID or too few dwords.
    assert_eq!(SupportedProtocol::parse(&[0x0200_0401, 0, 0, 0]), None);
    assert_eq!(SupportedProtocol::parse(&[0x0200_0402, 0, 0]), None);
}

#[test]
fn protocol_speed_ids() {
    // A USB 2 protocol with three PSIs (PSIC 3 in bits 28..31 of dword 2):
    //   low:  PSIV 2, PSIE 1 (kb/s, bits 4..5), PSIM 1500 (16..31): 0x05dc_0012
    //   full: PSIV 1, PSIE 2 (Mb/s), PSIM 12:                       0x000c_0021
    //   high: PSIV 3, PSIE 2, PSIM 480 (0x1e0):                     0x01e0_0023
    let p = SupportedProtocol::parse(&[0x0200_0002, NAME_USB, 0x3000_0301, 0]).unwrap();
    assert_eq!(p.psi_count, 3);
    let psis = [0x05dc_0012, 0x000c_0021, 0x01e0_0023];
    assert_eq!(Psi(psis[0]).bits_per_second(), 1_500_000);
    assert_eq!(Psi(psis[2]).bits_per_second(), 480_000_000);
    assert_eq!(Psi(psis[1]).value(), 1);
    assert_eq!(p.speed_class(&psis, 2), Some(SpeedClass::Low));
    assert_eq!(p.speed_class(&psis, 1), Some(SpeedClass::Full));
    assert_eq!(p.speed_class(&psis, 3), Some(SpeedClass::High));
    assert_eq!(p.speed_class(&psis, 4), None);
    // USB 3.1 Gen2: PSIV 5, PSIE 3 (Gb/s), PLT 0, PFD (8), LP 1 (14..15), PSIM 10:
    // 10 << 16 | 1 << 14 | 1 << 8 | 3 << 4 | 5 = 0x000a_4135.
    let g2 = Psi(0x000a_4135);
    assert_eq!((g2.value(), g2.exponent(), g2.link_type()), (5, 3, 0));
    assert!(g2.full_duplex());
    assert_eq!(g2.link_protocol(), 1);
    assert_eq!(g2.bits_per_second(), 10_000_000_000);
    let p3 = SupportedProtocol::parse(&[0x0310_0002, NAME_USB, 0x1000_0105, 0]).unwrap();
    assert_eq!(p3.minor, 0x10);
    assert_eq!(p3.speed_class(&[0x000a_4135], 5), Some(SpeedClass::Super));
}

// ---- TRBs (6.4) ---------------------------------------------------------------------------

#[test]
fn transfer_trbs() {
    // Normal (6.4.1.1): length 0x200 (0..16), TD size 3 (17..21) = 0x6_0000, interrupter 1
    // (22..31) = 0x40_0000: 0x0046_0200. Type 1 << 10 = 0x400 | IOC 0x20 | CH 0x10 | ISP 0x4.
    let n = Trb::normal(0x1_2345_6780, 0x200, 3, 1, flag::IOC | flag::ISP | flag::CH);
    assert_eq!(n.0, [0x2345_6780, 1, 0x0046_0200, 0x434]);
    assert_eq!(n.trb_type(), ty::NORMAL);
    assert_eq!((n.transfer_length(), n.td_size()), (0x200, 3));
    // DIR_IN is not a Normal TRB flag and is dropped; TD size saturates at 31.
    let n = Trb::normal(0, 0x1_0000, 40, 0x3ff, flag::DIR_IN | flag::ENT);
    assert_eq!(n.0[2], 0x1_0000 | 31 << 17 | 0x3ff << 22);
    assert_eq!(n.0[3], 0x402);

    // Setup Stage (6.4.1.2.1): GET_DESCRIPTOR(DEVICE, 18) is 80 06 00 01 00 00 12 00, so
    // dword 0 = 0x0100_0680, dword 1 = 0x0012_0000; length 8; type 2 << 10 = 0x800, IDT 0x40,
    // TRT IN = 3 << 16: 0x0003_0840.
    let s = Setup::get_descriptor(desc_type::DEVICE, 0, 18);
    let t = Trb::setup_stage(&s, 0, 0);
    assert_eq!(t.0, [0x0100_0680, 0x0012_0000, 8, 0x0003_0840]);
    // SET_ADDRESS(5): 00 05 05 00 00 00 00 00, no data stage (TRT 0).
    let t = Trb::setup_stage(&Setup::set_address(5), 2, flag::IOC);
    assert_eq!(t.0, [0x0005_0500, 0, 8 | 2 << 22, 0x0860]);
    // HID SET_REPORT with one OUT byte: 21 09 00 02 00 00 01 00, TRT OUT = 2 << 16.
    let sr = Setup {
        request_type: 0x21,
        request: 9,
        value: 0x200,
        index: 0,
        length: 1,
    };
    assert_eq!(Trt::for_setup(&sr), Trt::Out);
    assert_eq!(
        Trb::setup_stage(&sr, 0, 0).0,
        [0x0200_0921, 0x0001_0000, 8, 0x0002_0840]
    );

    // Data Stage (6.4.1.2.2): type 3 << 10 = 0xc00, ISP 4, DIR (16).
    let d = Trb::data_stage(0x8000_0000, 18, 0, true, 0, flag::ISP);
    assert_eq!(d.0, [0x8000_0000, 0, 18, 0x0001_0c04]);
    // Status Stage (6.4.1.2.3): type 4 << 10 = 0x1000, IOC 0x20; OUT after an IN data stage.
    assert!(!Trb::status_in(&s));
    assert!(Trb::status_in(&Setup::set_address(5)));
    assert!(Trb::status_in(&sr));
    assert_eq!(Trb::status_stage(false, 0, flag::IOC).0, [0, 0, 0, 0x1020]);
    assert_eq!(
        Trb::status_stage(true, 1, flag::IOC).0,
        [0, 0, 1 << 22, 0x0001_1020]
    );

    // Link (6.4.4.1): type 6 << 10 = 0x1800, TC 2, CH 0x10.
    assert_eq!(
        Trb::link(0x1000_000f, true, 0, 0).0,
        [0x1000_0000, 0, 0, 0x1802]
    );
    assert_eq!(Trb::link(0x1000_0000, false, 0, flag::CH).0[3], 0x1810);
    // Event Data (6.4.4.2): type 7 << 10 = 0x1c00.
    assert_eq!(
        Trb::event_data(0xdead_beef_0000_0010, 0, flag::IOC).0,
        [0x10, 0xdead_beef, 0, 0x1c20]
    );
    // No Op (6.4.4.3): type 8 << 10 = 0x2000.
    assert_eq!(Trb::noop_transfer(0, flag::IOC).0, [0, 0, 0, 0x2020]);

    // Cycle bit handling.
    let mut c = Trb::noop_transfer(0, 0);
    assert!(!c.cycle());
    c.set_cycle(true);
    assert_eq!(c.0[3], 0x2001);
    assert_eq!(c.with_cycle(false).0[3], 0x2000);
}

#[test]
fn command_trbs() {
    // 6.4.3: type in bits 10..15, slot ID 24..31, endpoint ID 16..20.
    assert_eq!(Trb::noop_command().0, [0, 0, 0, 23 << 10]); // 0x5c00
    assert_eq!(Trb::enable_slot(0).0[3], 0x2400);
    assert_eq!(Trb::enable_slot(5).0[3], 0x0005_2400);
    assert_eq!(Trb::disable_slot(3).0[3], 0x0300_2800);
    // Address Device: type 11 << 10 = 0x2c00, BSR bit 9 = 0x200, slot 1 << 24.
    assert_eq!(
        Trb::address_device(0x4000_1040, 1, true).0,
        [0x4000_1040, 0, 0, 0x0100_2e00]
    );
    assert_eq!(
        Trb::address_device(0x2_4000_104f, 1, false).0,
        [0x4000_1040, 2, 0, 0x0100_2c00]
    );
    // Configure Endpoint: 12 << 10 = 0x3000; DC (bit 9).
    assert_eq!(
        Trb::configure_endpoint(0x5000, 2).0,
        [0x5000, 0, 0, 0x0200_3000]
    );
    assert_eq!(Trb::deconfigure(2).0, [0, 0, 0, 0x0200_3200]);
    // Evaluate Context: 13 << 10 = 0x3400.
    assert_eq!(Trb::evaluate_context(0x5000, 2).0[3], 0x0200_3400);
    // Reset Endpoint slot 1 DCI 3 TSP: 0x3800 | 0x200 | 3 << 16 | 1 << 24.
    assert_eq!(Trb::reset_endpoint(1, 3, true).0[3], 0x0103_3a00);
    assert_eq!(Trb::reset_endpoint(1, 3, false).0[3], 0x0103_3800);
    // Stop Endpoint slot 4 DCI 2 SP (23): 0x3c00 | 0x80_0000 | 0x2_0000 | 4 << 24.
    assert_eq!(Trb::stop_endpoint(4, 2, true).0[3], 0x0482_3c00);
    assert_eq!(Trb::stop_endpoint(4, 2, false).0[3], 0x0402_3c00);
    // Set TR Dequeue: DCS bit 0, SCT bits 1..3, stream ID dword 2 bits 16..31; 16 << 10.
    assert_eq!(
        Trb::set_tr_dequeue(1, 1, 0x1234_5670, true, 0, 0).0,
        [0x1234_5671, 0, 0, 0x0101_4000]
    );
    assert_eq!(
        Trb::set_tr_dequeue(1, 5, 0x1_1234_567f, true, 7, 1).0,
        [0x1234_5673, 1, 0x0007_0000, 0x0105_4000]
    );
    // Reset Device: 17 << 10 = 0x4400.
    assert_eq!(Trb::reset_device(9).0[3], 0x0900_4400);
}

// ---- events (6.4.2) and completion codes (6.4.5) ------------------------------------------

#[test]
fn event_decoding() {
    // Transfer Event (6.4.2.1): EP0 of slot 1 finished the TRB at 0x7fe0_1020. dword 2:
    // code 1 (24..31), residual 0; dword 3: cycle, type 32 << 10 = 0x8000, EP ID 1 (16..20),
    // slot 1 (24..31) = 0x0101_8001.
    let e = Event::decode(&Trb([0x7fe0_1020, 0, 0x0100_0000, 0x0101_8001]));
    assert_eq!(
        e,
        Event::Transfer {
            pointer: 0x7fe0_1020,
            length: 0,
            code: CompletionCode::SUCCESS,
            endpoint: 1,
            slot: 1,
            event_data: false,
        }
    );
    // Short packet on slot 2 DCI 3 (EP 1 IN), 10 bytes not transferred: code 13.
    let e = Event::decode(&Trb([0x7fe0_2040, 0, 0x0d00_000a, 0x0203_8001]));
    let Event::Transfer {
        length,
        code,
        endpoint,
        slot,
        ..
    } = e
    else {
        panic!("{e:?}")
    };
    assert_eq!(
        (length, code, endpoint, slot),
        (10, CompletionCode::SHORT_PACKET, 3, 2)
    );
    assert_eq!(code.action(), Action::Short);
    // From an Event Data TRB: ED (bit 2), length = EDTLA 0x200, pointer = the data.
    let e = Event::decode(&Trb([0xcafe_f00d, 1, 0x0100_0200, 0x0203_8005]));
    assert_eq!(
        e,
        Event::Transfer {
            pointer: 0x1_cafe_f00d,
            length: 0x200,
            code: CompletionCode::SUCCESS,
            endpoint: 3,
            slot: 2,
            event_data: true,
        }
    );
    // Residual uses all 24 bits.
    let Event::Transfer { length, .. } = Event::decode(&Trb([0, 0, 0x01ff_ffff, 0x8001])) else {
        panic!()
    };
    assert_eq!(length, 0xff_ffff);

    // Command Completion (6.4.2.2): Enable Slot gave slot 1; type 33 << 10 = 0x8400.
    let e = Event::decode(&Trb([0x7fd0_0000, 0, 0x0100_0000, 0x0100_8401]));
    assert_eq!(
        e,
        Event::CommandCompletion {
            pointer: 0x7fd0_0000,
            parameter: 0,
            code: CompletionCode::SUCCESS,
            slot: 1,
            vf: 0,
        }
    );
    // No slots available (9).
    let Event::CommandCompletion { code, .. } =
        Event::decode(&Trb([0x7fd0_0010, 0, 0x0900_0000, 0x8401]))
    else {
        panic!()
    };
    assert_eq!(code.action(), Action::NoResources);

    // Port Status Change (6.4.2.3): port 5 in dword 0 bits 24..31; type 34 << 10 = 0x8800.
    assert_eq!(
        Event::decode(&Trb([0x0500_0000, 0, 0x0100_0000, 0x8801])),
        Event::PortStatusChange {
            port: 5,
            code: CompletionCode::SUCCESS
        }
    );
    // Host Controller (6.4.2.6): Event Ring Full (21); type 37 << 10 = 0x9400.
    assert_eq!(
        Event::decode(&Trb([0, 0, 0x1500_0000, 0x9401])),
        Event::HostController {
            code: CompletionCode::EVENT_RING_FULL
        }
    );
    // MFINDEX Wrap (6.4.2.8): type 39 << 10 = 0x9c00.
    assert_eq!(
        Event::decode(&Trb([0, 0, 0x0100_0000, 0x9c00])),
        Event::MfindexWrap {
            code: CompletionCode::SUCCESS
        }
    );
    // Device Notification (6.4.2.7): type 38 << 10 = 0x9800, notification type 1 (4..7) =
    // function wake, data from dword 0 bit 8 up.
    assert_eq!(
        Event::decode(&Trb([0x0000_2310, 0, 0x0100_0000, 0x0300_9801])),
        Event::DeviceNotification {
            notification: 1,
            data: 0x23,
            slot: 3,
            code: CompletionCode::SUCCESS
        }
    );
    // Bandwidth request (35) and doorbell (36) events.
    assert_eq!(
        Event::decode(&Trb([0, 0, 0x0100_0000, 0x0400_8c01])),
        Event::BandwidthRequest {
            slot: 4,
            code: CompletionCode::SUCCESS
        }
    );
    assert_eq!(
        Event::decode(&Trb([3, 0, 0x0100_0000, 0x0402_9001])),
        Event::Doorbell {
            reason: 3,
            slot: 4,
            vf: 2,
            code: CompletionCode::SUCCESS
        }
    );
    // A transfer TRB on the event ring is not an event.
    assert_eq!(
        Event::decode(&Trb::noop_transfer(0, 0)),
        Event::Unknown { trb_type: 8 }
    );
}

#[test]
fn completion_codes() {
    use Action::*;
    // Table 6-90, every defined code with its handling.
    let table: [(u8, Action, bool); 36] = [
        (0, Bug, false),
        (1, Done, false),
        (2, Retry, false),
        (3, Retry, true),
        (4, Retry, true),
        (5, Bug, false),
        (6, Stall, true),
        (7, NoResources, false),
        (8, NoResources, false),
        (9, NoResources, false),
        (10, Bug, false),
        (11, DeviceGone, false),
        (12, DeviceGone, false),
        (13, Short, false),
        (14, Retry, false),
        (15, Retry, false),
        (16, NoResources, false),
        (17, Bug, false),
        (18, Retry, false),
        (19, Bug, false),
        (20, Retry, false),
        (21, NoResources, false),
        (22, DeviceGone, false),
        (23, Retry, false),
        (24, Stopped, false),
        (25, Stopped, false),
        (26, Stopped, false),
        (27, Stopped, false),
        (28, Stopped, false),
        (29, Bug, false),
        (31, Retry, false),
        (32, NoResources, false),
        (33, Bug, false),
        (34, Bug, false),
        (35, NoResources, false),
        (36, Retry, true),
    ];
    for (c, action, halts) in table {
        let code = CompletionCode(c);
        assert_eq!(code.action(), action, "{c} {}", code.name());
        assert_eq!(code.halts_endpoint(), halts, "{c}");
        assert_eq!(code.is_ok(), c == 1 || c == 13);
        assert!(!code.name().is_empty());
    }
    assert_eq!(CompletionCode::STALL_ERROR.name(), "stall error");
    assert_eq!(CompletionCode(30).name(), "reserved");
    assert_eq!(CompletionCode(30).action(), Bug);
    assert_eq!(CompletionCode(200).name(), "vendor-defined error");
    assert_eq!(CompletionCode(250).name(), "vendor-defined info");
    // Every value has a name and an action and none panics.
    for c in 0..=255u8 {
        let _ = (CompletionCode(c).name(), CompletionCode(c).action());
    }
}

// ---- contexts (6.2) -----------------------------------------------------------------------

fn ep(address: u8, transfer: TransferType, max_packet: u16, interval: u8) -> Endpoint {
    Endpoint {
        address,
        transfer,
        max_packet,
        interval,
        extra_transactions: 0,
        companion: None,
    }
}

#[test]
fn device_context_index() {
    // 4.5.1: DCI = 2 x endpoint number + direction (IN = 1); EP0 = 1.
    assert_eq!(dci(0x00), 1);
    assert_eq!(dci(0x80), 1);
    assert_eq!(dci(0x01), 2);
    assert_eq!(dci(0x81), 3);
    assert_eq!(dci(0x02), 4);
    assert_eq!(dci(0x0f), 30);
    assert_eq!(dci(0x8f), 31);
    for n in 1..16u8 {
        assert_eq!(dci(n), 2 * n);
        assert_eq!(dci(0x80 | n), 2 * n + 1);
    }
}

#[test]
fn input_control_context() {
    // 6.2.5.1: drop flags dword 0 (bits 0..1 reserved), add flags dword 1, dword 7:
    // configuration (0..7), interface (8..15), alternate (16..23).
    let c = InputControl {
        drop: 0b1011,
        add: 0b1001,
        configuration: 1,
        interface: 2,
        alternate: 3,
    };
    assert_eq!(c.encode(), [0b1000, 0b1001, 0, 0, 0, 0, 0, 0x0003_0201]);
    assert_eq!(InputControl::decode(&c.encode()).add, 0b1001);
}

#[test]
fn slot_contexts() {
    // High-speed device on root port 3: speed 3 (20..23) = 0x30_0000, context entries 1
    // (27..31) = 0x0800_0000; root port 3 in dword 1 bits 16..23.
    let s = SlotContext::for_device(PortSpeed::HIGH, 0, 3, None);
    assert_eq!(s.encode(), [0x0830_0000, 0x0003_0000, 0, 0, 0, 0, 0, 0]);
    // Full-speed device on port 4 of a high-speed hub (slot 2) on root port 1: route 0x4,
    // speed 1 << 20, TT hub slot 2 (dword 2 bits 0..7), TT port 4 (8..15).
    let s = SlotContext::for_device(PortSpeed::FULL, 0x4, 1, Some((2, 4, false)));
    assert_eq!(
        s.encode(),
        [0x0810_0004, 0x0001_0000, 0x0000_0402, 0, 0, 0, 0, 0]
    );
    // A multi-TT high-speed hub with 7 ports, TT think time 16 FS bit times (TTT 1, bits
    // 16..17), on root port 2: MTT (25), Hub (26), entries 1 (27):
    // 0x0200_0000 | 0x0400_0000 | 0x0800_0000 | 0x30_0000 = 0x0e30_0000; ports in dword 1
    // bits 24..31: 0x0702_0000; dword 2 0x0001_0000; interrupter 5 (22..31) = 0x0140_0000.
    let mut h = SlotContext::for_device(PortSpeed::HIGH, 0, 2, None);
    h.set_hub(7, 16, true);
    h.interrupter = 5;
    h.max_exit_latency = 0x1234;
    assert_eq!(
        h.encode(),
        [0x0e30_0000, 0x0702_1234, 0x0141_0000, 0, 0, 0, 0, 0]
    );
    assert_eq!(SlotContext::decode(&h.encode()), h);
    for (bits, ttt) in [(8, 0), (16, 1), (24, 2), (32, 3)] {
        h.set_hub(4, bits, false);
        assert_eq!(h.ttt, ttt);
    }
    // Output: device address 5 (dword 3 bits 0..7), state Addressed 2 (27..31).
    let out = SlotContext::decode(&[0x0830_0000, 0x0003_0000, 0, 0x1000_0005, 0, 0, 0, 0]);
    assert_eq!(out.device_address, 5);
    assert_eq!(out.state(), SlotState::Addressed);
    assert_eq!(out.speed, 3);
    assert_eq!(out.root_port, 3);
    assert_eq!(out.context_entries, 1);
    assert_eq!(
        SlotContext::decode(&[0, 0, 0, 3 << 27, 0, 0, 0, 0]).state(),
        SlotState::Configured
    );
}

#[test]
fn endpoint_contexts() {
    // Default control endpoint, high speed, 64 bytes, ring at 0x1000_0000 with DCS 1.
    // dword 1: CErr 3 (1..2) = 6, type 4 (3..5) = 0x20, max packet 64 (16..31) = 0x40_0000.
    // dword 4: average TRB length 8.
    let c = EndpointContext::control(64, 0x1000_0000, true);
    assert_eq!(c.encode(), [0, 0x0040_0026, 0x1000_0001, 0, 8, 0, 0, 0]);

    // High-speed interrupt IN, 8 bytes, bInterval 4: interval 3 (16..23) = 0x3_0000;
    // dword 1: 6 | type 7 << 3 = 0x38 | 8 << 16 = 0x0008_003e; dword 4: avg 1024 = 0x400 and
    // Max ESIT Payload 8 in bits 16..31 = 0x0008_0400.
    let k = EndpointContext::for_endpoint(
        SpeedClass::High,
        &ep(0x81, TransferType::Interrupt, 8, 4),
        0x2000_0000,
        true,
    );
    assert_eq!(
        k.encode(),
        [
            0x0003_0000,
            0x0008_003e,
            0x2000_0001,
            0,
            0x0008_0400,
            0,
            0,
            0
        ]
    );
    // The same at full speed, bInterval 10 ms: floor(log2(10)) + 3 = 6.
    let k = EndpointContext::for_endpoint(
        SpeedClass::Full,
        &ep(0x81, TransferType::Interrupt, 8, 10),
        0x2000_0000,
        true,
    );
    assert_eq!(k.encode()[0], 0x0006_0000);
    // High-speed bulk OUT 512: type 2 << 3 = 0x10, 512 << 16 = 0x0200_0000; avg 3072 = 0xc00.
    let b = EndpointContext::for_endpoint(
        SpeedClass::High,
        &ep(0x02, TransferType::Bulk, 512, 0),
        0x3000_0040,
        false,
    );
    assert_eq!(
        b.encode(),
        [0, 0x0200_0016, 0x3000_0040, 0, 0x0000_0c00, 0, 0, 0]
    );
    // High-speed high-bandwidth isochronous IN: 1024 bytes x 3 transactions, bInterval 1.
    // CErr 0; type 5 << 3 = 0x28; max burst 2 (8..15) = 0x200; 1024 << 16 = 0x0400_0000;
    // ESIT 3072 = 0xc00: dword 4 = 0x0c00_0c00 (avg 3072 too).
    let mut hb = ep(0x81, TransferType::Isochronous, 1024, 1);
    hb.extra_transactions = 2;
    let i = EndpointContext::for_endpoint(SpeedClass::High, &hb, 0x4000_0000, true);
    assert_eq!(
        i.encode(),
        [0, 0x0400_0228, 0x4000_0001, 0, 0x0c00_0c00, 0, 0, 0]
    );
    // SuperSpeed bulk IN 1024, burst 15: 6 | 6 << 3 = 0x30 | 15 << 8 = 0xf00 | 0x0400_0000.
    let mut sb = ep(0x81, TransferType::Bulk, 1024, 0);
    sb.companion = Some(SsEndpointCompanion {
        max_burst: 15,
        attributes: 4, // streams: not enabled by this driver
        bytes_per_interval: 0,
    });
    let s = EndpointContext::for_endpoint(SpeedClass::Super, &sb, 0x5000_0000, true);
    assert_eq!(s.encode()[1], 0x0400_0f36);
    assert_eq!(s.max_pstreams, 0);
    assert_eq!(s.max_esit_payload, 0);
    // SuperSpeed interrupt IN 1024, burst 2, 3072 bytes per interval, bInterval 4:
    // interval 3; dword 1 = 6 | 0x38 | 0x200 | 0x0400_0000 = 0x0400_023e; dword 4 =
    // 1024 | 3072 << 16 = 0x0c00_0400.
    let mut si = ep(0x81, TransferType::Interrupt, 1024, 4);
    si.companion = Some(SsEndpointCompanion {
        max_burst: 2,
        attributes: 0,
        bytes_per_interval: 3072,
    });
    let s = EndpointContext::for_endpoint(SpeedClass::Super, &si, 0x5000_0000, true);
    assert_eq!(
        s.encode(),
        [
            0x0003_0000,
            0x0400_023e,
            0x5000_0001,
            0,
            0x0c00_0400,
            0,
            0,
            0
        ]
    );
    // SuperSpeed isochronous OUT, mult 2 (dword 0 bits 8..9 = 0x200), burst 15, 48 KiB per
    // interval (0xc000), bInterval 1 -> 0: dword 0 0x200, dword 1 CErr 0 | type 1 << 3 = 8 |
    // 0xf00 | 0x0400_0000, dword 4 = 3072 | 0xc000 << 16.
    let mut so = ep(0x02, TransferType::Isochronous, 1024, 1);
    so.companion = Some(SsEndpointCompanion {
        max_burst: 15,
        attributes: 2,
        bytes_per_interval: 0xc000,
    });
    let s = EndpointContext::for_endpoint(SpeedClass::Super, &so, 0x6000_0000, false);
    assert_eq!(
        s.encode(),
        [0x200, 0x0400_0f08, 0x6000_0000, 0, 0xc000_0c00, 0, 0, 0]
    );

    // Max ESIT Payload above 64 KiB splits: bits 16..23 to dword 0 bits 24..31.
    let mut big = s;
    big.max_esit_payload = 0x12_3456;
    let e = big.encode();
    assert_eq!(e[0] >> 24, 0x12);
    assert_eq!(e[4] >> 16, 0x3456);
    assert_eq!(EndpointContext::decode(&e).max_esit_payload, 0x12_3456);
    // 64-bit dequeue pointer 0x1_2345_6789_abc0: dword 2 = low half with DCS in bit 0,
    // dword 3 = high half.
    let mut d = c;
    d.dequeue = 0x1_2345_6789_abc0;
    d.dcs = true;
    let e = d.encode();
    assert_eq!((e[2], e[3]), (0x6789_abc1, 0x0001_2345));
    assert_eq!(EndpointContext::decode(&e), d);
    // Output states (dword 0 bits 0..2).
    let mut w = c.encode();
    w[0] |= 2;
    assert_eq!(
        EndpointContext::decode(&w).endpoint_state(),
        EndpointState::Halted
    );
    w[0] = (w[0] & !7) | 3;
    assert_eq!(
        EndpointContext::decode(&w).endpoint_state(),
        EndpointState::Stopped
    );
    // Endpoint types for every transfer/direction pair (Table 6-9).
    for (t, i, want) in [
        (TransferType::Isochronous, false, 1),
        (TransferType::Bulk, false, 2),
        (TransferType::Interrupt, false, 3),
        (TransferType::Control, false, 4),
        (TransferType::Control, true, 4),
        (TransferType::Isochronous, true, 5),
        (TransferType::Bulk, true, 6),
        (TransferType::Interrupt, true, 7),
    ] {
        assert_eq!(EndpointType::new(t, i) as u8, want);
    }
    // Round trip over pseudo-random field values.
    let mut rng = Rng(42);
    for _ in 0..2000 {
        let r = rng.next();
        let x = EndpointContext {
            state: (r & 7) as u8,
            mult: ((r >> 3) & 3) as u8,
            max_pstreams: ((r >> 5) & 0x1f) as u8,
            lsa: r & (1 << 10) != 0,
            interval: (r >> 11) as u8,
            max_esit_payload: rng.next() & 0xff_ffff,
            error_count: ((r >> 19) & 3) as u8,
            ep_type: EndpointType::new(TransferType::Bulk, r & (1 << 21) != 0),
            hid: r & (1 << 22) != 0,
            max_burst: (r >> 24) as u8,
            max_packet: rng.next() as u16,
            dequeue: u64::from(rng.next()) << 32 | u64::from(rng.next() & !0xf),
            dcs: r & (1 << 23) != 0,
            average_trb_length: rng.next() as u16,
        };
        assert_eq!(EndpointContext::decode(&x.encode()), x);
    }
}

#[test]
fn context_placement_both_sizes() {
    for (size, n) in [(ContextSize::Bytes32, 8usize), (ContextSize::Bytes64, 16)] {
        assert_eq!(size.entry_dwords(), n);
        assert_eq!(size.input_context_bytes(), 33 * n * 4);
        assert_eq!(size.device_context_bytes(), 32 * n * 4);
        let mut words = [0xffff_ffffu32; 33 * 16];
        assert!(InputContext::new(&mut words[..33 * n - 1], size).is_none());
        let mut ic = InputContext::new(&mut words, size).unwrap();
        ic.clear();
        // Add the slot (A0) and EP0 (A1) for Address Device.
        ic.set_control(&InputControl {
            add: 0b11,
            ..Default::default()
        });
        ic.set_slot(&SlotContext::for_device(PortSpeed::SUPER, 0, 5, None));
        assert!(ic.set_endpoint(1, &EndpointContext::control(512, 0x1000, true)));
        assert!(ic.set_endpoint(31, &EndpointContext::control(8, 0x2000, true)));
        assert!(!ic.set_endpoint(0, &EndpointContext::control(8, 0, true)));
        assert!(!ic.set_endpoint(32, &EndpointContext::control(8, 0, true)));
        assert_eq!(ic.control().add, 3);
        // Entry k of the input context starts at dword k * n: control 0, slot 1, DCI d at d+1.
        assert_eq!(InputContext::entry_offset(size, 2), 2 * n);
        assert_eq!(words[1], 3);
        // Slot: speed 4 << 20 | 1 << 27.
        assert_eq!(words[n], 0x0840_0000);
        assert_eq!(words[n + 1], 0x0005_0000);
        // EP0 at entry 2: dword 1 = 6 | 0x20 | 512 << 16.
        assert_eq!(words[2 * n + 1], 0x0200_0026);
        assert_eq!(words[2 * n + 2], 0x1001);
        assert_eq!(words[32 * n + 2], 0x2001);
        // The upper half of 64-byte entries was zeroed, and nothing ran past the end.
        assert!(
            words[..33 * n]
                .iter()
                .skip(2 * n + 8)
                .take(n - 8)
                .all(|&w| w == 0)
        );
        assert!(words[33 * n..].iter().all(|&w| w == 0xffff_ffff));

        // Output device context: slot at entry 0, DCI d at entry d.
        let mut dev = [0u32; 32 * 16];
        dev[3] = 2 << 27 | 7; // addressed, address 7
        dev[3 * n] = 1; // DCI 3 running
        dev[3 * n + 1] = 0x0008_003e;
        let dc = DeviceContext::new(&dev, size).unwrap();
        assert_eq!(dc.slot().device_address, 7);
        assert_eq!(dc.slot().state(), SlotState::Addressed);
        let e3 = dc.endpoint(3).unwrap();
        assert_eq!(e3.endpoint_state(), EndpointState::Running);
        assert_eq!(e3.ep_type, EndpointType::InterruptIn);
        assert_eq!(e3.max_packet, 8);
        assert!(dc.endpoint(0).is_none());
        assert!(dc.endpoint(32).is_none());
        assert!(DeviceContext::new(&dev[..32 * n - 1], size).is_none());
    }
    assert_eq!(ContextSize::from_hccparams1(4), ContextSize::Bytes64);
    assert_eq!(ContextSize::from_hccparams1(!4), ContextSize::Bytes32);
}

// ---- arithmetic -----------------------------------------------------------------------------

#[test]
fn route_strings() {
    // 8.9: tier 1 port in bits 0..3, tier 2 in 4..7, ...
    assert_eq!(route_string(&[]), Some(0));
    assert_eq!(route_string(&[1]), Some(0x1));
    assert_eq!(route_string(&[3, 5]), Some(0x53));
    assert_eq!(route_string(&[1, 2, 3, 4, 5]), Some(0x54321));
    assert_eq!(route_string(&[15, 15, 15, 15, 15]), Some(0xfffff));
    // Ports above 15 clamp to 15.
    assert_eq!(route_string(&[16, 200]), Some(0xff));
    assert_eq!(route_string(&[1, 2, 3, 4, 5, 6]), None);
    assert_eq!(route_string(&[1, 0]), None);
    assert_eq!(route_depth(0), 0);
    assert_eq!(route_depth(0x53), 2);
    assert_eq!(route_depth(0xfffff), 5);
    assert_eq!(route_child(0, 3), Some(3));
    assert_eq!(route_child(0x53, 2), Some(0x253));
    assert_eq!(route_child(0x53, 31), Some(0xf53));
    assert_eq!(route_child(0x54321, 1), None);
    assert_eq!(route_child(0x1, 0), None);
    // route_child down a chain gives route_string of the chain.
    let mut rng = Rng(7);
    for _ in 0..1000 {
        let depth = (rng.next() % 6) as usize;
        let mut ports = [0u8; 5];
        let mut r = 0;
        for (t, p) in ports.iter_mut().enumerate().take(depth.min(5)) {
            *p = (rng.next() % 40) as u8 + 1;
            r = route_child(r, *p).unwrap();
            assert_eq!(route_depth(r), t + 1);
        }
        assert_eq!(route_string(&ports[..depth.min(5)]), Some(r));
    }
}

#[test]
fn interval_table() {
    use SpeedClass::*;
    use TransferType::*;
    // Table 6-12, row by row.
    // HS/SS interrupt and isochronous: bInterval 1..16 -> bInterval - 1.
    for speed in [High, Super] {
        for t in [Interrupt, Isochronous] {
            for b in 1..=16u8 {
                assert_eq!(interval(speed, t, b), b - 1);
            }
            assert_eq!(interval(speed, t, 0), 0);
            assert_eq!(interval(speed, t, 17), 15);
            assert_eq!(interval(speed, t, 255), 15);
        }
    }
    // FS isochronous: 2^(bInterval-1) frames = 2^(bInterval+2) microframes.
    for b in 1..=16u8 {
        assert_eq!(interval(Full, Isochronous, b), b + 2);
    }
    assert_eq!(interval(Full, Isochronous, 0), 3);
    assert_eq!(interval(Full, Isochronous, 40), 18);
    // FS/LS interrupt: largest 2^n microframes <= bInterval x 8.
    let fs: [(u8, u8); 14] = [
        (1, 3),
        (2, 4),
        (3, 4),
        (4, 5),
        (7, 5),
        (8, 6),
        (10, 6),
        (15, 6),
        (16, 7),
        (32, 8),
        (64, 9),
        (127, 9),
        (128, 10),
        (255, 10),
    ];
    for speed in [Low, Full] {
        for (b, want) in fs {
            assert_eq!(interval(speed, Interrupt, b), want, "{speed:?} {b}");
        }
        assert_eq!(interval(speed, Interrupt, 0), 3);
        // The resulting period never exceeds the requested one and is more than half of it.
        for b in 1..=255u8 {
            let period_uf = 1u32 << interval(speed, Interrupt, b);
            assert!(period_uf <= u32::from(b) * 8 && period_uf * 2 > u32::from(b) * 8);
        }
    }
    // Control and bulk: 0 at every speed (HS NAK rate not programmed).
    for speed in [Low, Full, High, Super] {
        for b in [0, 1, 4, 255] {
            assert_eq!(interval(speed, Control, b), 0);
            assert_eq!(interval(speed, Bulk, b), 0);
        }
    }
}

#[test]
fn esit_and_average_trb() {
    use SpeedClass::*;
    let mut e = ep(0x81, TransferType::Interrupt, 64, 1);
    assert_eq!(max_esit_payload(Full, &e), 64);
    assert_eq!(
        max_esit_payload(Low, &ep(0x81, TransferType::Interrupt, 8, 10)),
        8
    );
    e.extra_transactions = 1;
    assert_eq!(max_esit_payload(High, &e), 128);
    e.max_packet = 1024;
    e.extra_transactions = 2;
    assert_eq!(max_esit_payload(High, &e), 3072);
    // Without a companion SuperSpeed falls back to one packet.
    assert_eq!(max_esit_payload(Super, &e), 1024);
    e.companion = Some(SsEndpointCompanion {
        max_burst: 1,
        attributes: 0,
        bytes_per_interval: 2048,
    });
    assert_eq!(max_esit_payload(Super, &e), 2048);
    assert_eq!(
        max_esit_payload(High, &ep(0x02, TransferType::Bulk, 512, 0)),
        0
    );
    assert_eq!(
        max_esit_payload(Full, &ep(0x00, TransferType::Control, 64, 0)),
        0
    );
    // 4.14.1.1.
    assert_eq!(average_trb_length(TransferType::Control), 8);
    assert_eq!(average_trb_length(TransferType::Interrupt), 1024);
    assert_eq!(average_trb_length(TransferType::Bulk), 3072);
    assert_eq!(average_trb_length(TransferType::Isochronous), 3072);
}

#[test]
fn td_sizes() {
    // 4.11.2.4: 1000 bytes, max packet 512: TDPC = 2. First TRB of 512: 2 - 1 = 1. Last: 0.
    assert_eq!(td_size(1000, 512, 512, false), 1);
    assert_eq!(td_size(1000, 1000, 512, true), 0);
    // TRBs not aligned to packets: 1224 bytes in 300 + 700 + 224, TDPC = 3.
    // After 300: 3 - 0 = 3; after 1000: 3 - 1 = 2; last: 0.
    assert_eq!(td_size(1224, 300, 512, false), 3);
    assert_eq!(td_size(1224, 1000, 512, false), 2);
    assert_eq!(td_size(1224, 1224, 512, true), 0);
    // 1 MiB with 64 KiB TRBs: 2048 - 128 = 1920, saturated to 31.
    assert_eq!(td_size(1 << 20, 1 << 16, 512, false), 31);
    // Near the end the count drops below 31: after 1 MiB - 3 x 512, 3 packets remain.
    assert_eq!(td_size(1 << 20, (1 << 20) - 3 * 512, 512, false), 3);
    assert_eq!(td_size(100, 50, 0, false), 0);
}

#[test]
fn trb_chunks() {
    // 0x1_0000_f000 + 0x2_0000: 0x1000 up to the 64 KiB boundary, one full 64 KiB, then the
    // remaining 0xf000.
    let c: Vec<_> = Chunks::new(0x1_0000_f000, 0x2_0000).collect();
    assert_eq!(
        c,
        [
            (0x1_0000_f000, 0x1000),
            (0x1_0001_0000, 0x1_0000),
            (0x1_0002_0000, 0xf000)
        ]
    );
    assert_eq!(Chunks::new(0x1234, 0).collect::<Vec<_>>(), [(0x1234, 0)]);
    assert_eq!(trb_count(0x1_0000, 0x1_0000), 1);
    assert_eq!(trb_count(0x1_0001, 0x1_0000), 2);
    // Property: contiguous, complete, no piece crosses or exceeds 64 KiB.
    let mut rng = Rng(99);
    for _ in 0..5000 {
        let addr = u64::from(rng.next()) << 8 | u64::from(rng.next() & 0xff);
        let len = rng.next() % 0x5_0000;
        let mut at = addr;
        let mut total = 0;
        for (a, l) in Chunks::new(addr, len) {
            assert_eq!(a, at);
            assert!(l <= 0x1_0000);
            if l > 0 {
                assert_eq!(a >> 16, (a + u64::from(l) - 1) >> 16);
            }
            at += u64::from(l);
            total += l;
        }
        assert_eq!(total, len);
    }
}

#[test]
fn whole_tds() {
    // 0x30 bytes at 0xfff0 on a 64-byte endpoint: 0x10 up to the boundary + 0x20. TDPC 1.
    // TRB 1: length 0x10, TD size 1 (1 - 0) << 17 = 0x2_0000; CH: 0x400 | 0x10 | ISP 4.
    // TRB 2: length 0x20, TD size 0, IOC: 0x400 | 0x20 | 4.
    let mut out = [Trb::default(); 4];
    let n = normal_td(
        0xfff0,
        0x30,
        64,
        0,
        flag::ISP | flag::CH | flag::IOC,
        &mut out,
    )
    .unwrap();
    assert_eq!(n, 2);
    assert_eq!(out[0].0, [0xfff0, 0, 0x0002_0010, 0x414]);
    assert_eq!(out[1].0, [0x1_0000, 0, 0x20, 0x424]);
    assert_eq!(normal_td(0xfff0, 0x30, 64, 0, 0, &mut out[..1]), None);
    // Zero-length TD: one Normal TRB of length 0 with IOC.
    assert_eq!(normal_td(0x100, 0, 64, 0, 0, &mut out), Some(1));
    assert_eq!(out[0].0, [0x100, 0, 0, 0x420]);

    // GET_DESCRIPTOR(CONFIGURATION, 255) into 0x4000_0000: setup (TRT IN), data stage IN with
    // ISP and TD size 0 (only TRB of the data TD), status OUT with IOC.
    let s = Setup::get_descriptor(desc_type::CONFIGURATION, 0, 255);
    let n = control_td(&s, 0x4000_0000, 64, 0, &mut out).unwrap();
    assert_eq!(n, 3);
    assert_eq!(out[0].0, [0x0200_0680, 0x00ff_0000, 8, 0x0003_0840]);
    assert_eq!(out[1].0, [0x4000_0000, 0, 255, 0x0001_0c04]);
    assert_eq!(out[2].0, [0, 0, 0, 0x1020]);
    // No data stage: setup + status IN.
    assert_eq!(
        control_td(&Setup::set_configuration(1), 0, 64, 0, &mut out),
        Some(2)
    );
    assert_eq!(out[1].0, [0, 0, 0, 0x0001_1020]);
    // A data stage crossing 64 KiB: Data Stage TRB (CH, TD size 1) then a Normal TRB.
    // 0x40 bytes at 0xffe0, max packet 64 -> TDPC 1; first piece 0x20: 1 - 0 = 1.
    let s = Setup::get_descriptor(desc_type::STRING, 1, 0x40);
    assert_eq!(control_td(&s, 0xffe0, 64, 0, &mut out), Some(4));
    assert_eq!(out[1].0, [0xffe0, 0, 0x0002_0020, 0x0001_0c14]);
    assert_eq!(out[2].0, [0x1_0000, 0, 0x20, 0x404]);
    assert_eq!(out[3].0[3], 0x1020);
    assert_eq!(control_td(&s, 0xffe0, 64, 0, &mut out[..3]), None);
}

// ---- rings (4.9) --------------------------------------------------------------------------

/// The controller's side of a producer ring: consumes TRBs whose cycle bit matches its
/// consumer cycle state, follows Link TRBs and toggles on TC (4.9.2, 4.11.5.1).
#[derive(Clone)]
struct Hc {
    deq: u16,
    ccs: bool,
    last_chain: bool,
}

impl Hc {
    fn run(&mut self, mem: &[Trb], base: u64, out: &mut Vec<(u16, Trb)>) {
        for _ in 0..mem.len() * 2 {
            let t = mem[usize::from(self.deq)];
            if t.cycle() != self.ccs {
                return;
            }
            if t.trb_type() == ty::LINK {
                assert_eq!(t.parameter(), base, "link target");
                assert_eq!(t.chain(), self.last_chain, "link chain follows the TD");
                assert_eq!(usize::from(self.deq), mem.len() - 1, "link only at the end");
                if t.0[3] & flag::TC != 0 {
                    self.ccs = !self.ccs;
                }
                self.deq = 0;
            } else {
                self.last_chain = t.chain();
                out.push((self.deq, t));
                self.deq += 1;
            }
        }
        panic!("controller looped");
    }
}

#[test]
fn producer_small_ring() {
    // 4 slots: 0..2 carry work, 3 is the link; one slot stays empty, so 2 outstanding.
    let mut p = Producer::new(4).unwrap();
    assert_eq!(
        (p.size(), p.link_index(), p.capacity(), p.free()),
        (4, 3, 2, 2)
    );
    assert!(p.is_empty());
    assert!(Producer::new(2).is_none());
    assert!(Producer::new(4097).is_none());
    let base = 0x9000_0000;
    let mut log = Vec::new();
    let a = Trb::noop_command();
    assert_eq!(
        p.push(base, &[a], |i, t, pub_| log.push((i, t, pub_))),
        Ok(0)
    );
    assert_eq!(log, [(0, a.with_cycle(true), true)]);
    assert_eq!(p.push(base, &[a], |_, _, _| {}), Ok(1));
    assert_eq!(p.free(), 0);
    assert_eq!(p.push(base, &[a], |_, _, _| panic!()), Err(RingError::Full));
    assert_eq!(
        p.push(base, &[a, a, a], |_, _, _| panic!()),
        Err(RingError::TooLong)
    );
    assert_eq!(
        p.push(base, &[], |_, _, _| panic!()),
        Err(RingError::TooLong)
    );
    // Completion of slot 0 (command completion event pointing at base + 0).
    assert_eq!(p.index_of(base, base), Some(0));
    assert!(p.retire(0));
    assert!(!p.retire(0)); // already retired
    assert_eq!(p.free(), 1);
    // Slot 2 is followed by the link: link written (cycle 1, TC) before the command itself.
    log.clear();
    assert_eq!(
        p.push(base, &[a], |i, t, pub_| log.push((i, t, pub_))),
        Ok(2)
    );
    let link = Trb::link(base, true, 0, 0).with_cycle(true);
    assert_eq!(link.0, [0x9000_0000, 0, 0, 0x1803]);
    assert_eq!(log, [(3, link, false), (2, a.with_cycle(true), true)]);
    // Second lap writes cycle 0.
    assert_eq!((p.enqueue_index(), p.cycle()), (0, false));
    assert!(p.retire(2));
    assert!(p.is_empty());
    log.clear();
    assert_eq!(
        p.push(base, &[a], |i, t, pub_| log.push((i, t, pub_))),
        Ok(0)
    );
    assert_eq!(log, [(0, a, true)]);
    // index_of rejects addresses that are not work slots.
    assert_eq!(p.index_of(base, base + 0x20), Some(2));
    assert_eq!(p.index_of(base, base + 0x30), None); // the link
    assert_eq!(p.index_of(base, base + 8), None);
    assert_eq!(p.index_of(base, base - 16), None);
    assert!(!p.retire(1)); // not outstanding
    assert!(!p.retire(3));
    // Skipping everything queued: Set TR Dequeue to the enqueue slot with the current cycle.
    assert_eq!(p.skip_target(base), (base + 16, false));
    p.discard_all();
    assert!(p.is_empty());
    assert_eq!(p.free(), 2);
}

#[test]
fn producer_laps() {
    // A transfer ring of 8 slots driven through many laps with TDs of 1..=4 TRBs, the
    // controller model consuming at random moments. Checks: the controller sees exactly the
    // TRBs pushed, in order; it never sees part of a TD before the whole TD is written; link
    // TRBs carry the chain bit of the TD they sit in; free() matches the outstanding count.
    let base = 0x4_0000_0000u64;
    let len = 8u16;
    let mut mem = std::vec![Trb::default(); usize::from(len)];
    let mut p = Producer::new(len).unwrap();
    let mut hc = Hc {
        deq: 0,
        ccs: true,
        last_chain: false,
    };
    let mut rng = Rng(2024);
    let mut serial = 0u32;
    let mut seen = 0u32;
    // (last slot, last serial, TRB count) of TDs pushed and not retired.
    let mut pending: Vec<(u16, u32, u16)> = Vec::new();
    let mut outstanding = 0u16;
    let mut laps = 0;
    let mut cycle = p.cycle();
    for _ in 0..3000 {
        let n = (rng.next() % 4 + 1) as usize;
        let mut td = [Trb::default(); 4];
        for (k, t) in td.iter_mut().enumerate().take(n) {
            let f = if k + 1 < n { flag::CH } else { flag::IOC };
            *t = Trb::normal(u64::from(serial + k as u32), 1, 0, 0, f);
        }
        let first_serial = serial;
        let res = {
            let hc_now = hc.clone();
            let mem_ref = &mut mem;
            p.push(base, &td[..n], |i, t, publish| {
                mem_ref[usize::from(i)] = t;
                if !publish {
                    // The controller must not reach any TRB of this TD yet.
                    let mut probe = hc_now.clone();
                    let mut got = Vec::new();
                    probe.run(mem_ref, base, &mut got);
                    assert!(got.iter().all(|(_, t)| (t.0[0]) < first_serial));
                }
            })
        };
        match res {
            Ok(last) => {
                serial += n as u32;
                outstanding += n as u16;
                pending.push((last, serial - 1, n as u16));
            }
            Err(RingError::Full) => assert!(p.free() < n as u16),
            Err(e) => panic!("{e:?}"),
        }
        assert_eq!(p.free(), p.capacity() - outstanding);
        if p.cycle() != cycle {
            cycle = p.cycle();
            laps += 1;
        }
        // Let the controller run now and then, and retire completed TDs from its "events".
        if rng.next().is_multiple_of(3) || res.is_err() {
            let mut got = Vec::new();
            hc.run(&mem, base, &mut got);
            for (_, t) in &got {
                assert_eq!(t.0[0], seen, "in order, nothing skipped or repeated");
                seen += 1;
            }
            while let Some(&(last, last_serial, count)) = pending.first() {
                if last_serial >= seen {
                    break;
                }
                assert_eq!(
                    p.index_of(base, Producer::address_of(base, last)),
                    Some(last)
                );
                assert!(p.retire(last));
                outstanding -= count;
                pending.remove(0);
            }
            assert_eq!(p.free(), p.capacity() - outstanding);
        }
    }
    assert!(laps > 100, "{laps}");
    assert!(seen > 2000);
}

#[test]
fn event_ring_consumer() {
    // The controller produces events with its producer cycle state; software consumes while
    // the cycle bit matches, over several laps of a 16-entry segment.
    let base = 0x8000_0000u64;
    assert!(EventRing::new(15).is_none());
    assert!(EventRing::new(4097).is_none());
    let mut ring = EventRing::new(16).unwrap();
    assert_eq!(ring.size(), 16);
    let mut mem = [Trb::default(); 16];
    let (mut hc_enq, mut hc_pcs) = (0usize, true);
    let mut produced = 0u32;
    let mut consumed = 0u32;
    let mut rng = Rng(5);
    // Nothing is ready in zeroed memory.
    assert!(!ring.is_ready(&mem[0]));
    for _ in 0..500 {
        // The controller may fill up to the slot before software's dequeue pointer (4.9.4).
        let room = (usize::from(ring.dequeue_index()) + 16 - hc_enq - 1) % 16;
        let k = (rng.next() as usize % 6).min(room);
        for _ in 0..k {
            let t = Trb([produced, 0, 0x0100_0000, 0x8800]).with_cycle(hc_pcs);
            mem[hc_enq] = t;
            produced += 1;
            hc_enq += 1;
            if hc_enq == 16 {
                hc_enq = 0;
                hc_pcs = !hc_pcs;
            }
        }
        while ring.is_ready(&mem[usize::from(ring.dequeue_index())]) {
            let t = mem[usize::from(ring.dequeue_index())];
            assert_eq!(t.0[0], consumed);
            assert!(matches!(Event::decode(&t), Event::PortStatusChange { .. }));
            consumed += 1;
            ring.advance();
        }
        assert_eq!(consumed, produced);
        // ERDP: the dequeue slot's address with EHB (bit 3).
        assert_eq!(
            ring.erdp(base),
            (base + 16 * u64::from(ring.dequeue_index())) | 8
        );
    }
    assert!(produced > 16 * 20);
    // Wrap: after the last slot, back to 0 with the cycle state flipped.
    let mut r = EventRing::new(16).unwrap();
    for _ in 0..15 {
        r.advance();
    }
    assert_eq!((r.dequeue_index(), r.cycle()), (15, true));
    assert_eq!(r.erdp(base), 0x8000_00f8);
    r.advance();
    assert_eq!((r.dequeue_index(), r.cycle()), (0, false));
    assert_eq!(r.erdp(base), 0x8000_0008);
}
