//! Extended capabilities (7): the list walker, USB Legacy Support (7.1) and Supported Protocol
//! (7.2).
//!
//! Every capability starts with a dword holding its ID (bits 0..7), the offset of the next one
//! in dwords relative to this one (bits 8..15, 0 = last) and capability-specific bits 16..31
//! (7, Table 7-1). The first one is at HCCPARAMS1.xECP dwords from the MMIO base.

use super::port::SpeedClass;

/// Capability IDs (7, Table 7-1).
pub mod id {
    pub const LEGACY_SUPPORT: u8 = 1;
    pub const SUPPORTED_PROTOCOL: u8 = 2;
    pub const EXTENDED_POWER_MANAGEMENT: u8 = 3;
    pub const IO_VIRTUALIZATION: u8 = 4;
    pub const MESSAGE_INTERRUPT: u8 = 5;
    pub const LOCAL_MEMORY: u8 = 6;
    pub const USB_DEBUG: u8 = 10;
    pub const EXTENDED_MESSAGE_INTERRUPT: u8 = 17;
}

/// One entry of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtCap {
    /// Byte offset of the capability from the MMIO base.
    pub offset: usize,
    pub id: u8,
    /// The whole first dword (capability-specific bits 16..31 included).
    pub header: u32,
}

/// Walks the capability list. `read(byte_offset)` returns the dword at that offset from the
/// MMIO base. The walk stops at the end of the list, at the first offset at or past `limit`
/// (the MMIO window size, so a broken next pointer cannot send reads outside it), and after 256
/// entries; next pointers are positive, so it cannot loop.
pub struct ExtCaps<F: FnMut(usize) -> u32> {
    next: Option<usize>,
    limit: usize,
    left: u16,
    read: F,
}

impl<F: FnMut(usize) -> u32> ExtCaps<F> {
    /// `first` is [`super::regs::Capabilities::ext_caps_offset`].
    pub fn new(first: Option<usize>, limit: usize, read: F) -> Self {
        ExtCaps {
            next: first,
            limit,
            left: 256,
            read,
        }
    }
}

impl<F: FnMut(usize) -> u32> Iterator for ExtCaps<F> {
    type Item = ExtCap;

    fn next(&mut self) -> Option<ExtCap> {
        let offset = self.next.take()?;
        if self.left == 0 || offset.checked_add(4)? > self.limit {
            return None;
        }
        self.left -= 1;
        let header = (self.read)(offset);
        let next = ((header >> 8) & 0xff) as usize;
        if next != 0 {
            self.next = Some(offset + next * 4);
        }
        Some(ExtCap {
            offset,
            id: header as u8,
            header,
        })
    }
}

/// USB Legacy Support capability (7.1): the BIOS/OS ownership handshake.
///
/// Handoff: write [`legacy::request_ownership`] to USBLEGSUP (its offset), wait until
/// [`legacy::bios_owned`] reads false (the BIOS may take up to a second), then write
/// [`legacy::disable_smis`] to USBLEGCTLSTS (offset + 4).
pub mod legacy {
    /// USBLEGSUP bit 16: HC BIOS Owned Semaphore.
    pub const BIOS_OWNED: u32 = 1 << 16;
    /// USBLEGSUP bit 24: HC OS Owned Semaphore.
    pub const OS_OWNED: u32 = 1 << 24;
    /// Offset of USBLEGCTLSTS from the capability.
    pub const CTLSTS: usize = 4;
    /// USBLEGCTLSTS SMI enables (RW): bits 0, 4, 13, 14, 15 (7.1.2, Table 7-3).
    pub const SMI_ENABLES: u32 = 1 | 1 << 4 | 1 << 13 | 1 << 14 | 1 << 15;
    /// USBLEGCTLSTS SMI events that are RW1C: bits 29, 30, 31.
    pub const SMI_EVENTS: u32 = 0b111 << 29;

    pub fn bios_owned(usblegsup: u32) -> bool {
        usblegsup & BIOS_OWNED != 0
    }

    pub fn os_owned(usblegsup: u32) -> bool {
        usblegsup & OS_OWNED != 0
    }

    /// The USBLEGSUP value that requests ownership (the other bits are RO or the BIOS's).
    pub fn request_ownership(usblegsup: u32) -> u32 {
        usblegsup | OS_OWNED
    }

    /// The USBLEGCTLSTS value that disables every SMI and clears the pending RW1C SMI events,
    /// leaving the RsvdP bits (1..3, 5..12, 17..19) as read. Read-only event bits are written 0.
    pub fn disable_smis(usblegctlsts: u32) -> u32 {
        const RSVDP: u32 = 0b1110 | 0xff << 5 | 0b111 << 17;
        (usblegctlsts & RSVDP) | SMI_EVENTS
    }
}

/// The name string of USB protocols, "USB " as a little-endian dword (7.2.2.1.2).
pub const NAME_USB: u32 = u32::from_le_bytes(*b"USB ");

/// Supported Protocol capability (7.2, Table 7-7): which root hub ports speak which USB
/// revision, and how their speed IDs map to bit rates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SupportedProtocol {
    /// Major revision (BCD: 0x02 USB 2, 0x03 USB 3).
    pub major: u8,
    /// Minor revision (BCD: 0x00, 0x10, 0x20).
    pub minor: u8,
    /// Name string ([`NAME_USB`] for USB).
    pub name: u32,
    /// Compatible port offset: the first root hub port (1-based) of this protocol.
    pub port_offset: u8,
    /// Compatible port count.
    pub port_count: u8,
    /// Protocol-defined bits 16..27 of dword 2 (shifted down to 0..11).
    pub protocol_defined: u16,
    /// Number of protocol speed ID dwords that follow (PSIC).
    pub psi_count: u8,
    /// Protocol slot type, for Enable Slot (dword 3 bits 0..4).
    pub slot_type: u8,
}

impl SupportedProtocol {
    /// Decodes the first four dwords. `None` if fewer are given or the ID is not 2.
    pub fn parse(d: &[u32]) -> Option<Self> {
        if d.len() < 4 || d[0] as u8 != id::SUPPORTED_PROTOCOL {
            return None;
        }
        Some(SupportedProtocol {
            minor: (d[0] >> 16) as u8,
            major: (d[0] >> 24) as u8,
            name: d[1],
            port_offset: d[2] as u8,
            port_count: (d[2] >> 8) as u8,
            protocol_defined: ((d[2] >> 16) & 0xfff) as u16,
            psi_count: (d[2] >> 28) as u8,
            slot_type: (d[3] & 0x1f) as u8,
        })
    }

    pub fn is_usb(&self) -> bool {
        self.name == NAME_USB
    }

    pub fn is_usb2(&self) -> bool {
        self.is_usb() && self.major == 2
    }

    pub fn is_usb3(&self) -> bool {
        self.is_usb() && self.major == 3
    }

    /// Whether root hub port `port` (1-based) belongs to this protocol.
    pub fn contains_port(&self, port: u8) -> bool {
        let first = u16::from(self.port_offset);
        let p = u16::from(port);
        first != 0 && p >= first && p < first + u16::from(self.port_count)
    }

    /// For a USB 2 protocol, the High-speed Only bit (protocol-defined bit 1, i.e. dword 2 bit
    /// 17, 7.2.2.1.3.1): the ports have no companion for low/full-speed devices.
    pub fn high_speed_only(&self) -> bool {
        self.is_usb2() && self.protocol_defined & 2 != 0
    }

    /// The speed class of port speed ID `psiv` on a port of this protocol, using the PSI dwords
    /// that follow the first four (`psis`, `psi_count` of them) or the default mapping when
    /// there are none.
    pub fn speed_class(&self, psis: &[u32], psiv: u8) -> Option<SpeedClass> {
        if self.psi_count == 0 {
            return super::port::PortSpeed(psiv).class();
        }
        let psi = psis
            .iter()
            .take(usize::from(self.psi_count))
            .map(|&d| Psi(d))
            .find(|p| p.value() == psiv)?;
        if self.major >= 3 {
            return Some(SpeedClass::Super);
        }
        let bps = psi.bits_per_second();
        Some(if bps <= 1_500_000 {
            SpeedClass::Low
        } else if bps <= 12_000_000 {
            SpeedClass::Full
        } else {
            SpeedClass::High
        })
    }
}

/// One Protocol Speed ID dword (7.2.1, Table 7-8). For asymmetric links the receive and
/// transmit rates come as two dwords with the same PSIV.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Psi(pub u32);

impl Psi {
    /// PSIV, bits 0..3: the value in PORTSC.Port Speed and the Slot Context.
    pub fn value(self) -> u8 {
        (self.0 & 0xf) as u8
    }
    /// PSIE, bits 4..5: 0 b/s, 1 kb/s, 2 Mb/s, 3 Gb/s.
    pub fn exponent(self) -> u8 {
        ((self.0 >> 4) & 3) as u8
    }
    /// PLT, bits 6..7: 0 symmetric, 2 asymmetric receive, 3 asymmetric transmit.
    pub fn link_type(self) -> u8 {
        ((self.0 >> 6) & 3) as u8
    }
    /// PFD, bit 8: full duplex.
    pub fn full_duplex(self) -> bool {
        self.0 & (1 << 8) != 0
    }
    /// LP, bits 14..15: link protocol (0 SuperSpeed, 1 SuperSpeedPlus).
    pub fn link_protocol(self) -> u8 {
        ((self.0 >> 14) & 3) as u8
    }
    /// PSIM, bits 16..31: mantissa.
    pub fn mantissa(self) -> u16 {
        (self.0 >> 16) as u16
    }
    /// PSIM x 1000^PSIE.
    pub fn bits_per_second(self) -> u64 {
        u64::from(self.mantissa()) * 1000u64.pow(u32::from(self.exponent()))
    }
}
