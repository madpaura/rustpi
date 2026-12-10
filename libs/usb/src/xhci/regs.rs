//! Capability (5.3), operational (5.4), runtime (5.5) and doorbell (5.6) registers.
//!
//! Offsets are in bytes from the base each section names. PORTSC has its own module
//! ([`super::port`]) because writing it safely is the hard part.

use super::context::ContextSize;

/// Capability register offsets from the MMIO base (5.3, Table 5-9).
pub mod cap {
    /// CAPLENGTH (8 bits) and, at byte 2, HCIVERSION (16 bits): read together as one dword.
    pub const CAPLENGTH: usize = 0x00;
    pub const HCSPARAMS1: usize = 0x04;
    pub const HCSPARAMS2: usize = 0x08;
    pub const HCSPARAMS3: usize = 0x0c;
    pub const HCCPARAMS1: usize = 0x10;
    pub const DBOFF: usize = 0x14;
    pub const RTSOFF: usize = 0x18;
    pub const HCCPARAMS2: usize = 0x1c;
    /// Dwords to read for [`super::Capabilities::parse`].
    pub const DWORDS: usize = 8;
}

/// HCCPARAMS1 flag bits (5.3.6, Table 5-13).
pub mod hcc1 {
    /// 64-bit addressing capability.
    pub const AC64: u32 = 1 << 0;
    /// Bandwidth negotiation capability.
    pub const BNC: u32 = 1 << 1;
    /// Context size: 1 = 64-byte contexts.
    pub const CSZ: u32 = 1 << 2;
    /// Port power control: PORTSC.PP is writable (otherwise ports are always powered).
    pub const PPC: u32 = 1 << 3;
    /// Port indicators.
    pub const PIND: u32 = 1 << 4;
    /// Light HC reset capability.
    pub const LHRC: u32 = 1 << 5;
    /// Latency tolerance messaging capability.
    pub const LTC: u32 = 1 << 6;
    /// No secondary SID support.
    pub const NSS: u32 = 1 << 7;
    /// Parse all event data.
    pub const PAE: u32 = 1 << 8;
    /// Stopped - short packet capability.
    pub const SPC: u32 = 1 << 9;
    /// Stopped EDTLA capability.
    pub const SEC: u32 = 1 << 10;
    /// Contiguous frame ID capability.
    pub const CFC: u32 = 1 << 11;
}

/// HCCPARAMS2 flag bits (5.3.9, Table 5-16).
pub mod hcc2 {
    pub const U3C: u32 = 1 << 0;
    /// Configure Endpoint command max exit latency too large capability.
    pub const CMC: u32 = 1 << 1;
    /// Force save context capability.
    pub const FSC: u32 = 1 << 2;
    /// Compliance transition capability.
    pub const CTC: u32 = 1 << 3;
    /// Large ESIT payload capability (Max ESIT Payload Hi is used).
    pub const LEC: u32 = 1 << 4;
    /// Configuration information capability (Input Control Context dword 7 is used).
    pub const CIC: u32 = 1 << 5;
    /// Extended TBC capability.
    pub const ETC: u32 = 1 << 6;
    pub const ETC_TSC: u32 = 1 << 7;
    /// Get/Set Extended Property capability.
    pub const GSC: u32 = 1 << 8;
    /// Virtualization based trusted I/O capability.
    pub const VTC: u32 = 1 << 9;
}

/// The capability registers decoded (5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// CAPLENGTH: offset of the operational registers from the MMIO base.
    pub cap_length: u8,
    /// HCIVERSION, BCD (0x0100, 0x0110, 0x0120).
    pub hci_version: u16,
    /// HCSPARAMS1 bits 0..7: MaxSlots.
    pub max_slots: u8,
    /// HCSPARAMS1 bits 8..18: MaxIntrs.
    pub max_interrupters: u16,
    /// HCSPARAMS1 bits 24..31: MaxPorts (root hub ports are numbered 1..=max_ports).
    pub max_ports: u8,
    /// HCSPARAMS2 bits 0..3: Isochronous Scheduling Threshold, raw (see [`Self::ist_microframes`]).
    pub ist: u8,
    /// HCSPARAMS2 bits 4..7: ERST Max, the log2 of the event ring segment table's maximum size.
    pub erst_max: u8,
    /// HCSPARAMS2 bits 21..25 (high five) and 27..31 (low five): Max Scratchpad Buffers.
    pub scratchpad_buffers: u16,
    /// HCSPARAMS2 bit 26: Scratchpad Restore.
    pub scratchpad_restore: bool,
    /// HCSPARAMS3 bits 0..7: U1 device exit latency, microseconds.
    pub u1_exit_latency: u8,
    /// HCSPARAMS3 bits 16..31: U2 device exit latency, microseconds.
    pub u2_exit_latency: u16,
    /// HCCPARAMS1, raw (flags in [`hcc1`]).
    pub hccparams1: u32,
    /// HCCPARAMS2, raw (flags in [`hcc2`]).
    pub hccparams2: u32,
    /// DBOFF: doorbell array offset from the MMIO base (bits 0..1 reserved, cleared).
    pub doorbell_offset: u32,
    /// RTSOFF: runtime registers offset from the MMIO base (bits 0..4 reserved, cleared).
    pub runtime_offset: u32,
}

impl Capabilities {
    /// Decodes the eight capability dwords read at offsets 0x00..0x1c, in order.
    pub fn parse(r: &[u32; cap::DWORDS]) -> Self {
        let hcs2 = r[2];
        Capabilities {
            cap_length: r[0] as u8,
            hci_version: (r[0] >> 16) as u16,
            max_slots: r[1] as u8,
            max_interrupters: ((r[1] >> 8) & 0x7ff) as u16,
            max_ports: (r[1] >> 24) as u8,
            ist: (hcs2 & 0xf) as u8,
            erst_max: ((hcs2 >> 4) & 0xf) as u8,
            scratchpad_buffers: (((hcs2 >> 21) & 0x1f) << 5 | (hcs2 >> 27)) as u16,
            scratchpad_restore: hcs2 & (1 << 26) != 0,
            u1_exit_latency: r[3] as u8,
            u2_exit_latency: (r[3] >> 16) as u16,
            hccparams1: r[4],
            hccparams2: r[7],
            doorbell_offset: r[5] & !0x3,
            runtime_offset: r[6] & !0x1f,
        }
    }

    /// Offset of the operational registers from the MMIO base.
    pub fn operational_offset(&self) -> usize {
        usize::from(self.cap_length)
    }

    /// The controller can use 64-bit addresses for its data structures.
    pub fn ac64(&self) -> bool {
        self.hccparams1 & hcc1::AC64 != 0
    }

    pub fn context_size(&self) -> ContextSize {
        ContextSize::from_hccparams1(self.hccparams1)
    }

    /// Ports must be powered by software (PORTSC.PP); otherwise they are always powered.
    pub fn port_power_control(&self) -> bool {
        self.hccparams1 & hcc1::PPC != 0
    }

    /// Max Primary Stream Array Size (HCCPARAMS1 bits 12..15): streams up to 2^(n+1).
    pub fn max_psa_size(&self) -> u8 {
        ((self.hccparams1 >> 12) & 0xf) as u8
    }

    /// Byte offset of the first extended capability from the MMIO base (HCCPARAMS1 bits 16..31
    /// hold it in dwords), or `None` if there is none.
    pub fn ext_caps_offset(&self) -> Option<usize> {
        match (self.hccparams1 >> 16) as usize {
            0 => None,
            dw => Some(dw * 4),
        }
    }

    /// Large ESIT payloads (above 48 KiB) are supported (HCCPARAMS2.LEC).
    pub fn large_esit(&self) -> bool {
        self.hccparams2 & hcc2::LEC != 0
    }

    /// The isochronous scheduling threshold in microframes: bit 3 set means bits 0..2 count
    /// whole frames (8 microframes each), clear means microframes (5.3.4).
    pub fn ist_microframes(&self) -> u32 {
        let n = u32::from(self.ist & 7);
        if self.ist & 8 != 0 { n * 8 } else { n }
    }

    /// Maximum number of event ring segment table entries: 2^ERST Max.
    pub fn erst_max_entries(&self) -> u32 {
        1 << self.erst_max
    }
}

/// Operational register offsets from the operational base (CAPLENGTH) (5.4, Table 5-18).
pub mod op {
    pub const USBCMD: usize = 0x00;
    pub const USBSTS: usize = 0x04;
    pub const PAGESIZE: usize = 0x08;
    pub const DNCTRL: usize = 0x14;
    /// 64-bit.
    pub const CRCR: usize = 0x18;
    /// 64-bit.
    pub const DCBAAP: usize = 0x30;
    pub const CONFIG: usize = 0x38;
    /// First port register set; each is 0x10 bytes (5.4.8 .. 5.4.11).
    pub const PORT_BASE: usize = 0x400;
    pub const PORT_STRIDE: usize = 0x10;
    /// Offsets within a port register set.
    pub const PORTSC: usize = 0x0;
    pub const PORTPMSC: usize = 0x4;
    pub const PORTLI: usize = 0x8;
    pub const PORTHLPMC: usize = 0xc;
}

/// Offset of root hub port `port`'s register set (ports are numbered from 1) from the
/// operational base; `None` for port 0.
pub fn port_offset(port: u8) -> Option<usize> {
    let p = usize::from(port).checked_sub(1)?;
    Some(op::PORT_BASE + p * op::PORT_STRIDE)
}

/// USBCMD bits (5.4.1, Table 5-20). All are plain RW, so read-modify-write is safe, but never
/// carry HCRST/LHCRST into a write by accident.
pub mod usbcmd {
    /// Run/Stop.
    pub const RS: u32 = 1 << 0;
    /// Host controller reset (self-clearing).
    pub const HCRST: u32 = 1 << 1;
    /// Interrupter enable.
    pub const INTE: u32 = 1 << 2;
    /// Host system error enable.
    pub const HSEE: u32 = 1 << 3;
    /// Light host controller reset.
    pub const LHCRST: u32 = 1 << 7;
    /// Controller save state.
    pub const CSS: u32 = 1 << 8;
    /// Controller restore state.
    pub const CRS: u32 = 1 << 9;
    /// Enable wrap event (MFINDEX wrap events).
    pub const EWE: u32 = 1 << 10;
    /// Enable U3 MFINDEX stop.
    pub const EU3S: u32 = 1 << 11;
    /// CEM enable.
    pub const CME: u32 = 1 << 13;
    /// Extended TBC enable.
    pub const ETE: u32 = 1 << 14;
    /// Extended TBC TRB status enable.
    pub const TSC_EN: u32 = 1 << 15;
    /// VTIO enable.
    pub const VTIOE: u32 = 1 << 16;
}

/// USBSTS bits (5.4.2, Table 5-21).
pub mod usbsts {
    /// HC halted (RO).
    pub const HCH: u32 = 1 << 0;
    /// Host system error (RW1C).
    pub const HSE: u32 = 1 << 2;
    /// Event interrupt (RW1C).
    pub const EINT: u32 = 1 << 3;
    /// Port change detect (RW1C).
    pub const PCD: u32 = 1 << 4;
    /// Save state status (RO).
    pub const SSS: u32 = 1 << 8;
    /// Restore state status (RO).
    pub const RSS: u32 = 1 << 9;
    /// Save/restore error (RW1C).
    pub const SRE: u32 = 1 << 10;
    /// Controller not ready (RO): wait for 0 before writing any other register after reset.
    pub const CNR: u32 = 1 << 11;
    /// Host controller error (RO).
    pub const HCE: u32 = 1 << 12;
    /// Every write-1-to-clear bit.
    pub const RW1C: u32 = HSE | EINT | PCD | SRE;
}

/// The USBSTS value that acknowledges `bits` (only its RW1C bits are kept; every other bit is
/// read-only or RsvdZ, so writing 0 there is harmless).
pub fn usbsts_ack(bits: u32) -> u32 {
    bits & usbsts::RW1C
}

/// The smallest page size in bytes the controller supports, from PAGESIZE (5.4.3: bit n set
/// means 2^(n+12) bytes). `None` if no bit is set.
pub fn page_size(pagesize: u32) -> Option<u32> {
    let bits = pagesize & 0xffff;
    if bits == 0 {
        None
    } else {
        Some(1 << (bits.trailing_zeros() + 12))
    }
}

/// CRCR bits (5.4.5, Table 5-24).
pub mod crcr {
    /// Ring cycle state: the consumer cycle state the controller starts with.
    pub const RCS: u64 = 1 << 0;
    /// Command stop (RW1S).
    pub const CS: u64 = 1 << 1;
    /// Command abort (RW1S).
    pub const CA: u64 = 1 << 2;
    /// Command ring running (RO).
    pub const CRR: u64 = 1 << 3;
    /// Pointer bits 6..63 (64-byte aligned).
    pub const PTR_MASK: u64 = !0x3f;
}

/// CRCR value that points the controller at a command ring (only while it is stopped, CRR = 0):
/// the ring address (64-byte aligned, low bits dropped) and the initial cycle state.
pub fn crcr(ring: u64, cycle: bool) -> u64 {
    (ring & crcr::PTR_MASK) | u64::from(cycle)
}

/// DCBAAP value (5.4.6): the device context base address array, 64-byte aligned.
pub fn dcbaap(addr: u64) -> u64 {
    addr & !0x3f
}

/// CONFIG register bits (5.4.7, Table 5-27).
pub mod config {
    /// U3 entry enable.
    pub const U3E: u32 = 1 << 8;
    /// Configuration information enable.
    pub const CIE: u32 = 1 << 9;
}

/// CONFIG value enabling `slots` device slots, keeping the old value's bits other than
/// MaxSlotsEn (bits 10..31 are RsvdP).
pub fn config(old: u32, slots: u8) -> u32 {
    (old & !0xff) | u32::from(slots)
}

/// Runtime register offsets from the runtime base (RTSOFF) (5.5, Table 5-35).
pub mod rt {
    /// Microframe index, bits 0..13 (5.5.1).
    pub const MFINDEX: usize = 0x00;
    /// Interrupter register set 0; each set is 0x20 bytes (5.5.2).
    pub const IR0: usize = 0x20;
    pub const IR_STRIDE: usize = 0x20;
    /// Offsets within an interrupter register set.
    pub const IMAN: usize = 0x00;
    pub const IMOD: usize = 0x04;
    pub const ERSTSZ: usize = 0x08;
    /// 64-bit.
    pub const ERSTBA: usize = 0x10;
    /// 64-bit.
    pub const ERDP: usize = 0x18;
}

/// Offset of interrupter `n`'s register set from the runtime base.
pub fn interrupter_offset(n: u16) -> usize {
    rt::IR0 + usize::from(n) * rt::IR_STRIDE
}

/// IMAN bits (5.5.2.1, Table 5-38).
pub mod iman {
    /// Interrupt pending (RW1C).
    pub const IP: u32 = 1 << 0;
    /// Interrupt enable (RW).
    pub const IE: u32 = 1 << 1;
}

/// The IMAN value that acknowledges a pending interrupt (IP is RW1C) and leaves the interrupter
/// enabled or disabled as given (IE is plain RW, so it must be written back).
pub fn iman_ack(enabled: bool) -> u32 {
    iman::IP | if enabled { iman::IE } else { 0 }
}

/// IMOD value (5.5.2.2): the minimum interval between interrupts in 250 ns units (bits 0..15)
/// and the down counter (bits 16..31, normally loaded with 0).
pub fn imod(interval_250ns: u16, counter: u16) -> u32 {
    u32::from(counter) << 16 | u32::from(interval_250ns)
}

/// ERSTSZ value (5.5.2.3.1): `entries` segments, keeping the RsvdP high half of `old`.
pub fn erstsz(old: u32, entries: u16) -> u32 {
    (old & 0xffff_0000) | u32::from(entries)
}

/// ERSTBA value (5.5.2.3.2): the table address (64-byte aligned), keeping the RsvdP low bits of
/// `old`. Writing ERSTBA is what enables the event ring, so write ERSTSZ and ERDP first.
pub fn erstba(old: u64, table: u64) -> u64 {
    (old & 0x3f) | (table & !0x3f)
}

/// ERDP bits (5.5.2.3.3, Table 5-44).
pub mod erdp {
    /// Dequeue ERST segment index, bits 0..2.
    pub const DESI_MASK: u64 = 0x7;
    /// Event handler busy (RW1C): set by the controller when it raises IP; cleared by writing 1.
    pub const EHB: u64 = 1 << 3;
    /// Pointer bits 4..63.
    pub const PTR_MASK: u64 = !0xf;
}

/// ERDP value after the handler consumed events up to (not including) `dequeue`, which lies in
/// ERST segment `segment`: writes the pointer and clears Event Handler Busy.
pub fn erdp(dequeue: u64, segment: u8) -> u64 {
    (dequeue & erdp::PTR_MASK) | (u64::from(segment) & erdp::DESI_MASK) | erdp::EHB
}

/// One Event Ring Segment Table entry (6.5, Table 6-95): the segment's address (64-byte aligned)
/// and its size in TRBs (16..=4096).
pub fn erst_entry(segment: u64, trbs: u16) -> [u32; 4] {
    let a = segment & !0x3f;
    [a as u32, (a >> 32) as u32, u32::from(trbs), 0]
}

/// Offset of doorbell register `slot` from the doorbell base (DBOFF) (5.6): 0 is the host
/// controller's (command ring), 1..=MaxSlots the device slots'.
pub fn doorbell_offset(slot: u8) -> usize {
    usize::from(slot) * 4
}

/// The value for doorbell 0 that announces new commands (DB Target 0 = command ring, 5.6).
pub fn doorbell_command() -> u32 {
    0
}

/// The value for a device slot's doorbell that announces new TRBs on endpoint `dci`
/// (DB Target bits 0..7, Table 5-43) and stream `stream` (DB Stream ID bits 16..31; 0 without
/// streams).
pub fn doorbell_endpoint(dci: u8, stream: u16) -> u32 {
    u32::from(stream) << 16 | u32::from(dci)
}
