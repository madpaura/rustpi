//! Device and input contexts (6.2).
//!
//! A Device Context (6.2.1) is 32 entries: the Slot Context, then the Endpoint Contexts for
//! device context indices (DCI) 1..=31. An Input Context (6.2.5) is the Input Control Context
//! followed by the same 32 entries. Each entry is 32 bytes, or 64 when HCCPARAMS1.CSZ is set; the
//! layouts below are the first 32 bytes and the upper half of a 64-byte entry is reserved
//! (written zero).
//!
//! The structs here are plain values with `encode`/`decode` to eight dwords; [`InputContext`]
//! and [`DeviceContext`] place them in a `u32` slice the kernel copies to or from its DMA memory.

use super::calc;
use super::port::{PortSpeed, SpeedClass};
use crate::desc::{Endpoint, TransferType};

/// Context entry size (HCCPARAMS1.CSZ, 5.3.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextSize {
    Bytes32,
    Bytes64,
}

impl ContextSize {
    pub fn from_hccparams1(hccparams1: u32) -> ContextSize {
        if hccparams1 & super::regs::hcc1::CSZ != 0 {
            ContextSize::Bytes64
        } else {
            ContextSize::Bytes32
        }
    }

    /// Dwords per context entry (8 or 16).
    pub const fn entry_dwords(self) -> usize {
        match self {
            ContextSize::Bytes32 => 8,
            ContextSize::Bytes64 => 16,
        }
    }

    /// Bytes of a Device Context (32 entries).
    pub const fn device_context_bytes(self) -> usize {
        32 * 4 * self.entry_dwords()
    }

    /// Bytes of an Input Context (33 entries).
    pub const fn input_context_bytes(self) -> usize {
        33 * 4 * self.entry_dwords()
    }
}

/// The device context index of an endpoint (4.5.1): 1 for the default control endpoint,
/// 2 x number + direction (1 = IN) for the others. Pass a bidirectional control endpoint other
/// than 0 with its IN bit set (its DCI is 2n + 1).
pub fn dci(endpoint_address: u8) -> u8 {
    let n = endpoint_address & 0x0f;
    if n == 0 {
        1
    } else {
        2 * n + (endpoint_address >> 7)
    }
}

/// Input Control Context (6.2.5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputControl {
    /// Drop Context flags D2..D31 (bit n = DCI n; bits 0..1 are reserved and dropped).
    pub drop: u32,
    /// Add Context flags A0..A31 (bit 0 = Slot Context, bit n = DCI n).
    pub add: u32,
    /// bConfigurationValue, interface number and alternate setting (dword 7; used only when
    /// CONFIG.CIE is set).
    pub configuration: u8,
    pub interface: u8,
    pub alternate: u8,
}

impl InputControl {
    pub fn encode(&self) -> [u32; 8] {
        [
            self.drop & !3,
            self.add,
            0,
            0,
            0,
            0,
            0,
            u32::from(self.alternate) << 16
                | u32::from(self.interface) << 8
                | u32::from(self.configuration),
        ]
    }

    pub fn decode(d: &[u32; 8]) -> Self {
        InputControl {
            drop: d[0],
            add: d[1],
            configuration: d[7] as u8,
            interface: (d[7] >> 8) as u8,
            alternate: (d[7] >> 16) as u8,
        }
    }
}

/// Slot states (6.2.2, Slot State field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    DisabledEnabled,
    Default,
    Addressed,
    Configured,
    Reserved(u8),
}

/// Slot Context (6.2.2, Figure 6-3 and Table 6-4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotContext {
    /// Dword 0 bits 0..19.
    pub route_string: u32,
    /// Dword 0 bits 20..23: the port speed ID (deprecated in 1.2 but still read by controllers).
    pub speed: u8,
    /// Dword 0 bit 25: Multi-TT.
    pub mtt: bool,
    /// Dword 0 bit 26: the device is a hub.
    pub hub: bool,
    /// Dword 0 bits 27..31: index of the last valid endpoint context (1 = only EP0).
    pub context_entries: u8,
    /// Dword 1 bits 0..15: max exit latency, microseconds.
    pub max_exit_latency: u16,
    /// Dword 1 bits 16..23: the root hub port (1-based) the device is reached through.
    pub root_port: u8,
    /// Dword 1 bits 24..31: number of downstream ports, if a hub.
    pub num_ports: u8,
    /// Dword 2 bits 0..7: slot ID of the high-speed hub whose transaction translator serves
    /// this low/full-speed device (0 if none).
    pub tt_hub_slot: u8,
    /// Dword 2 bits 8..15: port of that hub.
    pub tt_port: u8,
    /// Dword 2 bits 16..17: TT think time of a high-speed hub, 0..3 = 8..32 FS bit times.
    pub ttt: u8,
    /// Dword 2 bits 22..31.
    pub interrupter: u16,
    /// Dword 3 bits 0..7 (output only): USB device address the controller assigned.
    pub device_address: u8,
    /// Dword 3 bits 27..31 (output only).
    pub slot_state: u8,
}

impl SlotContext {
    /// The Slot Context for Address Device: route, speed, root port, one context entry (EP0),
    /// and for a low/full-speed device behind a high-speed hub, that hub's slot, the port on it
    /// and whether it is multi-TT (`tt`).
    pub fn for_device(
        speed: PortSpeed,
        route_string: u32,
        root_port: u8,
        tt: Option<(u8, u8, bool)>,
    ) -> Self {
        let (tt_hub_slot, tt_port, mtt) = tt.unwrap_or((0, 0, false));
        SlotContext {
            route_string: route_string & 0xf_ffff,
            speed: speed.0,
            context_entries: 1,
            root_port,
            tt_hub_slot,
            tt_port,
            mtt,
            ..Default::default()
        }
    }

    /// Marks the slot as a hub with `ports` downstream ports; `think_time_bits` is the hub
    /// descriptor's TT think time (8, 16, 24 or 32 FS bit times; ignored unless high speed) and
    /// `multi_tt` whether the hub runs one TT per port.
    pub fn set_hub(&mut self, ports: u8, think_time_bits: u8, multi_tt: bool) {
        self.hub = true;
        self.num_ports = ports;
        self.ttt = (think_time_bits / 8).clamp(1, 4) - 1;
        self.mtt = multi_tt;
    }

    pub fn encode(&self) -> [u32; 8] {
        [
            (self.route_string & 0xf_ffff)
                | u32::from(self.speed & 0xf) << 20
                | u32::from(self.mtt) << 25
                | u32::from(self.hub) << 26
                | u32::from(self.context_entries & 0x1f) << 27,
            u32::from(self.max_exit_latency)
                | u32::from(self.root_port) << 16
                | u32::from(self.num_ports) << 24,
            u32::from(self.tt_hub_slot)
                | u32::from(self.tt_port) << 8
                | u32::from(self.ttt & 3) << 16
                | u32::from(self.interrupter & 0x3ff) << 22,
            u32::from(self.device_address) | u32::from(self.slot_state & 0x1f) << 27,
            0,
            0,
            0,
            0,
        ]
    }

    pub fn decode(d: &[u32; 8]) -> Self {
        SlotContext {
            route_string: d[0] & 0xf_ffff,
            speed: ((d[0] >> 20) & 0xf) as u8,
            mtt: d[0] & (1 << 25) != 0,
            hub: d[0] & (1 << 26) != 0,
            context_entries: (d[0] >> 27) as u8,
            max_exit_latency: d[1] as u16,
            root_port: (d[1] >> 16) as u8,
            num_ports: (d[1] >> 24) as u8,
            tt_hub_slot: d[2] as u8,
            tt_port: (d[2] >> 8) as u8,
            ttt: ((d[2] >> 16) & 3) as u8,
            interrupter: (d[2] >> 22) as u16,
            device_address: d[3] as u8,
            slot_state: (d[3] >> 27) as u8,
        }
    }

    pub fn state(&self) -> SlotState {
        match self.slot_state {
            0 => SlotState::DisabledEnabled,
            1 => SlotState::Default,
            2 => SlotState::Addressed,
            3 => SlotState::Configured,
            n => SlotState::Reserved(n),
        }
    }
}

/// Endpoint types (6.2.3, Table 6-9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EndpointType {
    NotValid = 0,
    IsochOut = 1,
    BulkOut = 2,
    InterruptOut = 3,
    Control = 4,
    IsochIn = 5,
    BulkIn = 6,
    InterruptIn = 7,
}

impl EndpointType {
    pub fn new(transfer: TransferType, dir_in: bool) -> Self {
        match (transfer, dir_in) {
            (TransferType::Control, _) => EndpointType::Control,
            (TransferType::Isochronous, false) => EndpointType::IsochOut,
            (TransferType::Isochronous, true) => EndpointType::IsochIn,
            (TransferType::Bulk, false) => EndpointType::BulkOut,
            (TransferType::Bulk, true) => EndpointType::BulkIn,
            (TransferType::Interrupt, false) => EndpointType::InterruptOut,
            (TransferType::Interrupt, true) => EndpointType::InterruptIn,
        }
    }

    fn from_raw(v: u8) -> Self {
        match v & 7 {
            1 => EndpointType::IsochOut,
            2 => EndpointType::BulkOut,
            3 => EndpointType::InterruptOut,
            4 => EndpointType::Control,
            5 => EndpointType::IsochIn,
            6 => EndpointType::BulkIn,
            7 => EndpointType::InterruptIn,
            _ => EndpointType::NotValid,
        }
    }
}

/// Endpoint states (6.2.3, EP State field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointState {
    Disabled,
    Running,
    Halted,
    Stopped,
    Error,
    Reserved(u8),
}

/// Endpoint Context (6.2.3, Figure 6-4 and Table 6-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndpointContext {
    /// Dword 0 bits 0..2 (output only).
    pub state: u8,
    /// Dword 0 bits 8..9: Mult (SuperSpeed isochronous: bursts per interval minus one).
    pub mult: u8,
    /// Dword 0 bits 10..14: MaxPStreams (0 = no streams).
    pub max_pstreams: u8,
    /// Dword 0 bit 15: Linear Stream Array.
    pub lsa: bool,
    /// Dword 0 bits 16..23: period = 125 us x 2^interval ([`calc::interval`]).
    pub interval: u8,
    /// Max ESIT Payload: bits 0..15 in dword 4 bits 16..31, bits 16..23 in dword 0 bits 24..31.
    pub max_esit_payload: u32,
    /// Dword 1 bits 1..2: CErr, the number of retries on bus errors (3 except isochronous: 0).
    pub error_count: u8,
    /// Dword 1 bits 3..5.
    pub ep_type: EndpointType,
    /// Dword 1 bit 7: Host Initiate Disable.
    pub hid: bool,
    /// Dword 1 bits 8..15: Max Burst Size (packets per burst minus one).
    pub max_burst: u8,
    /// Dword 1 bits 16..31.
    pub max_packet: u16,
    /// Dwords 2..3: TR Dequeue Pointer (16-byte aligned, bits 4..63).
    pub dequeue: u64,
    /// Dword 2 bit 0: Dequeue Cycle State.
    pub dcs: bool,
    /// Dword 4 bits 0..15: Average TRB Length.
    pub average_trb_length: u16,
}

impl EndpointContext {
    /// The default control endpoint (DCI 1) with `max_packet` and its transfer ring.
    pub fn control(max_packet: u16, dequeue: u64, dcs: bool) -> Self {
        EndpointContext {
            state: 0,
            mult: 0,
            max_pstreams: 0,
            lsa: false,
            interval: 0,
            max_esit_payload: 0,
            error_count: 3,
            ep_type: EndpointType::Control,
            hid: false,
            max_burst: 0,
            max_packet,
            dequeue,
            dcs,
            average_trb_length: calc::average_trb_length(TransferType::Control),
        }
    }

    /// The context for an endpoint descriptor (with its SuperSpeed companion, if any) on a
    /// device of class `speed`, whose transfer ring starts at `dequeue` with cycle `dcs`.
    /// Streams are not set up (MaxPStreams 0).
    pub fn for_endpoint(speed: SpeedClass, ep: &Endpoint, dequeue: u64, dcs: bool) -> Self {
        let periodic = matches!(
            ep.transfer,
            TransferType::Interrupt | TransferType::Isochronous
        );
        let (max_burst, mult) = match speed {
            SpeedClass::Super => {
                let c = ep.companion;
                let burst = c.map_or(0, |c| c.max_burst.min(15));
                let mult = match (ep.transfer, c) {
                    (TransferType::Isochronous, Some(c)) => c.mult(),
                    _ => 0,
                };
                (burst, mult)
            }
            SpeedClass::High if periodic => (ep.extra_transactions.min(2), 0),
            _ => (0, 0),
        };
        let error_count = if ep.transfer == TransferType::Isochronous {
            0
        } else {
            3
        };
        EndpointContext {
            state: 0,
            mult,
            max_pstreams: 0,
            lsa: false,
            interval: calc::interval(speed, ep.transfer, ep.interval),
            max_esit_payload: calc::max_esit_payload(speed, ep),
            error_count,
            ep_type: EndpointType::new(ep.transfer, ep.is_in()),
            hid: false,
            max_burst,
            max_packet: ep.max_packet,
            dequeue,
            dcs,
            average_trb_length: calc::average_trb_length(ep.transfer),
        }
    }

    pub fn encode(&self) -> [u32; 8] {
        let esit = self.max_esit_payload & 0xff_ffff;
        let deq = (self.dequeue & !0xf) | u64::from(self.dcs);
        [
            u32::from(self.state & 7)
                | u32::from(self.mult & 3) << 8
                | u32::from(self.max_pstreams & 0x1f) << 10
                | u32::from(self.lsa) << 15
                | u32::from(self.interval) << 16
                | (esit >> 16) << 24,
            u32::from(self.error_count & 3) << 1
                | u32::from(self.ep_type as u8) << 3
                | u32::from(self.hid) << 7
                | u32::from(self.max_burst) << 8
                | u32::from(self.max_packet) << 16,
            deq as u32,
            (deq >> 32) as u32,
            u32::from(self.average_trb_length) | (esit & 0xffff) << 16,
            0,
            0,
            0,
        ]
    }

    pub fn decode(d: &[u32; 8]) -> Self {
        EndpointContext {
            state: (d[0] & 7) as u8,
            mult: ((d[0] >> 8) & 3) as u8,
            max_pstreams: ((d[0] >> 10) & 0x1f) as u8,
            lsa: d[0] & (1 << 15) != 0,
            interval: (d[0] >> 16) as u8,
            max_esit_payload: (d[0] >> 24) << 16 | d[4] >> 16,
            error_count: ((d[1] >> 1) & 3) as u8,
            ep_type: EndpointType::from_raw((d[1] >> 3) as u8),
            hid: d[1] & (1 << 7) != 0,
            max_burst: (d[1] >> 8) as u8,
            max_packet: (d[1] >> 16) as u16,
            dequeue: (u64::from(d[3]) << 32 | u64::from(d[2])) & !0xf,
            dcs: d[2] & 1 != 0,
            average_trb_length: d[4] as u16,
        }
    }

    pub fn endpoint_state(&self) -> EndpointState {
        match self.state {
            0 => EndpointState::Disabled,
            1 => EndpointState::Running,
            2 => EndpointState::Halted,
            3 => EndpointState::Stopped,
            4 => EndpointState::Error,
            n => EndpointState::Reserved(n),
        }
    }
}

fn eight(d: &[u32]) -> [u32; 8] {
    let mut a = [0; 8];
    a.copy_from_slice(&d[..8]);
    a
}

/// An Input Context being written into `words` (at least `input_context_bytes / 4` dwords).
pub struct InputContext<'a> {
    words: &'a mut [u32],
    size: ContextSize,
}

impl<'a> InputContext<'a> {
    /// `None` if `words` is too short.
    pub fn new(words: &'a mut [u32], size: ContextSize) -> Option<Self> {
        if words.len() < size.input_context_bytes() / 4 {
            return None;
        }
        Some(InputContext { words, size })
    }

    /// Zeroes the whole input context.
    pub fn clear(&mut self) {
        let n = self.size.input_context_bytes() / 4;
        self.words[..n].fill(0);
    }

    /// Writes entry `index` (0 control, 1 slot, 2..=32 DCI 1..=31), zeroing a 64-byte entry's
    /// upper half.
    fn put(&mut self, index: usize, v: [u32; 8]) {
        let n = self.size.entry_dwords();
        let e = &mut self.words[index * n..(index + 1) * n];
        e[..8].copy_from_slice(&v);
        e[8..].fill(0);
    }

    fn get(&self, index: usize) -> [u32; 8] {
        let n = self.size.entry_dwords();
        eight(&self.words[index * n..])
    }

    pub fn set_control(&mut self, c: &InputControl) {
        self.put(0, c.encode());
    }

    pub fn control(&self) -> InputControl {
        InputControl::decode(&self.get(0))
    }

    pub fn set_slot(&mut self, s: &SlotContext) {
        self.put(1, s.encode());
    }

    /// Writes the endpoint context for `dci` (1..=31); `false` if out of range.
    pub fn set_endpoint(&mut self, dci: u8, e: &EndpointContext) -> bool {
        if !(1..=31).contains(&dci) {
            return false;
        }
        self.put(usize::from(dci) + 1, e.encode());
        true
    }

    /// Dword offset of entry `index` in the input context (0 control, 1 slot, DCI + 1).
    pub fn entry_offset(size: ContextSize, index: usize) -> usize {
        index * size.entry_dwords()
    }
}

/// An output Device Context read from `words` (at least `device_context_bytes / 4` dwords).
pub struct DeviceContext<'a> {
    words: &'a [u32],
    size: ContextSize,
}

impl<'a> DeviceContext<'a> {
    pub fn new(words: &'a [u32], size: ContextSize) -> Option<Self> {
        if words.len() < size.device_context_bytes() / 4 {
            return None;
        }
        Some(DeviceContext { words, size })
    }

    pub fn slot(&self) -> SlotContext {
        SlotContext::decode(&eight(self.words))
    }

    /// The endpoint context for `dci` (1..=31).
    pub fn endpoint(&self, dci: u8) -> Option<EndpointContext> {
        if !(1..=31).contains(&dci) {
            return None;
        }
        let at = usize::from(dci) * self.size.entry_dwords();
        Some(EndpointContext::decode(&eight(&self.words[at..])))
    }
}
