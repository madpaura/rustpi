//! The arithmetic that is easy to get wrong: route strings, endpoint intervals, ESIT payloads,
//! TD sizes and splitting buffers into TRBs; and whole TDs built from them.

use super::port::SpeedClass;
use super::trb::{Trb, flag};
use crate::desc::{Endpoint, TransferType};
use crate::setup::Setup;

/// Hub tiers a route string can describe (8.9: 5 tiers of 4 bits, 20 bits).
pub const MAX_TIERS: usize = 5;

/// The route string (8.9, USB 3.2 10.1.3.2) of a device reached from a root port through
/// hubs: `ports[0]` is the port on the hub plugged into the root port, `ports[1]` the port on
/// the next hub, and so on. The root port itself is not part of it (it goes in the Slot
/// Context's Root Hub Port Number). Each tier is 4 bits starting at bit 0; port numbers above
/// 15 are clamped to 15. `None` for more than five tiers or a port 0.
pub fn route_string(ports: &[u8]) -> Option<u32> {
    if ports.len() > MAX_TIERS {
        return None;
    }
    let mut r = 0;
    for (tier, &p) in ports.iter().enumerate() {
        if p == 0 {
            return None;
        }
        r |= u32::from(p.min(15)) << (4 * tier);
    }
    Some(r)
}

/// Hub tiers below the root port in a route string (the number of nonzero nibbles from bit 0;
/// a valid route string has no port 0 before its last tier).
pub fn route_depth(route: u32) -> usize {
    (0..MAX_TIERS)
        .take_while(|t| (route >> (4 * t)) & 0xf != 0)
        .count()
}

/// The route string of the device on port `port` of the hub whose route string is
/// `hub_route`. `None` past five tiers or for port 0.
pub fn route_child(hub_route: u32, port: u8) -> Option<u32> {
    let depth = route_depth(hub_route);
    if depth >= MAX_TIERS || port == 0 {
        return None;
    }
    Some((hub_route & 0xf_ffff) | u32::from(port.min(15)) << (4 * depth))
}

/// floor(log2(n)) for n > 0.
fn log2(n: u32) -> u8 {
    (31 - n.leading_zeros()) as u8
}

/// The Endpoint Context Interval field (6.2.3.6, Table 6-12) from an endpoint descriptor's
/// `bInterval`; the service period is 125 us x 2^result.
///
/// - High/SuperSpeed interrupt and isochronous: `bInterval` 1..16 is already an exponent of
///   125 us units, period 2^(bInterval-1) microframes: result bInterval - 1 (0..15).
/// - Full-speed isochronous: 2^(bInterval-1) *frames* (1 ms = 8 x 125 us), so the exponent
///   gains 3: bInterval + 2 (3..18).
/// - Full/low-speed interrupt: `bInterval` is a plain count of frames 1..255; the largest
///   power of two not above it, in microframes: floor(log2(bInterval x 8)) =
///   floor(log2(bInterval)) + 3 (3..10).
/// - Control and bulk: 0 (the field is not used for them; a high-speed NAK rate is not
///   programmed).
///
/// Out-of-range `bInterval` values are clamped into the valid range (0 counts as 1).
pub fn interval(speed: SpeedClass, transfer: TransferType, b_interval: u8) -> u8 {
    match (transfer, speed) {
        (TransferType::Control | TransferType::Bulk, _) => 0,
        (TransferType::Interrupt, SpeedClass::Low | SpeedClass::Full) => {
            log2(u32::from(b_interval.max(1))) + 3
        }
        (TransferType::Isochronous, SpeedClass::Low | SpeedClass::Full) => {
            b_interval.clamp(1, 16) + 2
        }
        (_, SpeedClass::High | SpeedClass::Super) => b_interval.clamp(1, 16) - 1,
    }
}

/// Max ESIT Payload (6.2.3.8, 4.14.2): the bytes a periodic endpoint moves per service interval.
/// SuperSpeed: the companion's `wBytesPerInterval` (without a companion, max packet x (max
/// burst + 1) x (mult + 1) with burst and mult 0); high speed: max packet x (additional
/// transactions + 1); full/low speed: max packet. 0 for control and bulk.
pub fn max_esit_payload(speed: SpeedClass, ep: &Endpoint) -> u32 {
    if !matches!(
        ep.transfer,
        TransferType::Interrupt | TransferType::Isochronous
    ) {
        return 0;
    }
    let mps = u32::from(ep.max_packet);
    match speed {
        SpeedClass::Super => ep
            .companion
            .map_or(mps, |c| u32::from(c.bytes_per_interval)),
        SpeedClass::High => mps * (u32::from(ep.extra_transactions.min(2)) + 1),
        SpeedClass::Low | SpeedClass::Full => mps,
    }
}

/// Initial Average TRB Length (4.14.1.1): control 8, interrupt 1 KiB, bulk and isochronous
/// 3 KiB.
pub fn average_trb_length(transfer: TransferType) -> u16 {
    match transfer {
        TransferType::Control => 8,
        TransferType::Interrupt => 1024,
        TransferType::Bulk | TransferType::Isochronous => 3072,
    }
}

/// TD Size of a TRB (4.11.2.4): the packets of the TD still to go after this TRB, which is
/// TDPC - floor(bytes in this and the previous TRBs / max packet), where TDPC = ceil(TD length /
/// max packet), saturated at 31; 0 for the last TRB of the TD.
pub fn td_size(td_len: u32, sent_through_this: u32, max_packet: u16, last: bool) -> u8 {
    if last || max_packet == 0 {
        return 0;
    }
    let mps = u32::from(max_packet);
    let tdpc = td_len.div_ceil(mps);
    tdpc.saturating_sub(sent_through_this / mps).min(31) as u8
}

/// Splits `len` bytes at `addr` into TRB-sized pieces that never cross a 64 KiB boundary (a TRB
/// buffer may not, 6.4.1 and 4.11.7.1). A zero-length buffer yields one empty piece.
#[derive(Clone, Debug)]
pub struct Chunks {
    addr: u64,
    left: u32,
    started: bool,
}

impl Chunks {
    pub fn new(addr: u64, len: u32) -> Self {
        Chunks {
            addr,
            left: len,
            started: false,
        }
    }
}

impl Iterator for Chunks {
    /// (address, length).
    type Item = (u64, u32);

    fn next(&mut self) -> Option<(u64, u32)> {
        if self.left == 0 {
            if self.started {
                return None;
            }
            self.started = true;
            return Some((self.addr, 0));
        }
        self.started = true;
        let room = 0x1_0000 - (self.addr & 0xffff) as u32;
        let n = room.min(self.left);
        let piece = (self.addr, n);
        self.addr += u64::from(n);
        self.left -= n;
        Some(piece)
    }
}

/// TRBs needed for `len` bytes at `addr`.
pub fn trb_count(addr: u64, len: u32) -> usize {
    Chunks::new(addr, len).count()
}

/// Fills `out` with the Normal TRBs of one TD moving `len` bytes at `addr` on an endpoint with
/// `max_packet`: CH on all but the last, IOC on the last, TD Size per TRB, and `flags` (e.g.
/// ISP for IN) on every TRB. Returns the number written, or `None` if `out` is too short.
pub fn normal_td(
    addr: u64,
    len: u32,
    max_packet: u16,
    interrupter: u16,
    flags: u32,
    out: &mut [Trb],
) -> Option<usize> {
    let n = trb_count(addr, len);
    if out.len() < n {
        return None;
    }
    let mut sent = 0;
    for (i, (a, l)) in Chunks::new(addr, len).enumerate() {
        sent += l;
        let last = i + 1 == n;
        let f = (flags & !(flag::CH | flag::IOC)) | if last { flag::IOC } else { flag::CH };
        let size = td_size(len, sent, max_packet, last);
        out[i] = Trb::normal(a, l, size, interrupter, f);
    }
    Some(n)
}

/// Fills `out` with a whole control transfer (4.11.2.2): Setup Stage, for a request with a data
/// stage a Data Stage TRB followed by chained Normal TRBs for `buffer` (`setup.length` bytes;
/// ISP set when IN, so a short answer reports its residual), and the Status Stage with IOC in
/// the opposite direction (IN without data). Returns the number written, or `None` if `out` is
/// too short.
pub fn control_td(
    setup: &Setup,
    buffer: u64,
    max_packet: u16,
    interrupter: u16,
    out: &mut [Trb],
) -> Option<usize> {
    let len = u32::from(setup.length);
    let data = if len > 0 { trb_count(buffer, len) } else { 0 };
    let n = 2 + data;
    if out.len() < n {
        return None;
    }
    out[0] = Trb::setup_stage(setup, interrupter, 0);
    let dir_in = setup.is_in();
    let isp = if dir_in { flag::ISP } else { 0 };
    let mut sent = 0;
    if len > 0 {
        for (i, (a, l)) in Chunks::new(buffer, len).enumerate() {
            sent += l;
            let last = i + 1 == data;
            let f = isp | if last { 0 } else { flag::CH };
            let size = td_size(len, sent, max_packet, last);
            out[1 + i] = if i == 0 {
                Trb::data_stage(a, l, size, dir_in, interrupter, f)
            } else {
                Trb::normal(a, l, size, interrupter, f)
            };
        }
    }
    out[n - 1] = Trb::status_stage(Trb::status_in(setup), interrupter, flag::IOC);
    Some(n)
}
