//! Transfer Request Blocks (6.4): four little-endian dwords, the cycle bit in dword 3 bit 0 and
//! the TRB type in dword 3 bits 10..15 (6.4, Figure 6-1).
//!
//! Constructors leave the cycle bit clear: the ring ([`super::ring::Producer`]) sets it when it
//! places the TRB. Addresses have their reserved low bits dropped (TRBs and rings are 16-byte
//! aligned, input contexts 16-byte, 6.4.3.4).

use crate::setup::Setup;

/// TRB type codes (6.4.6, Table 6-91).
pub mod ty {
    pub const NORMAL: u8 = 1;
    pub const SETUP_STAGE: u8 = 2;
    pub const DATA_STAGE: u8 = 3;
    pub const STATUS_STAGE: u8 = 4;
    pub const ISOCH: u8 = 5;
    pub const LINK: u8 = 6;
    pub const EVENT_DATA: u8 = 7;
    pub const NOOP: u8 = 8;
    pub const ENABLE_SLOT: u8 = 9;
    pub const DISABLE_SLOT: u8 = 10;
    pub const ADDRESS_DEVICE: u8 = 11;
    pub const CONFIGURE_ENDPOINT: u8 = 12;
    pub const EVALUATE_CONTEXT: u8 = 13;
    pub const RESET_ENDPOINT: u8 = 14;
    pub const STOP_ENDPOINT: u8 = 15;
    pub const SET_TR_DEQUEUE: u8 = 16;
    pub const RESET_DEVICE: u8 = 17;
    pub const FORCE_EVENT: u8 = 18;
    pub const NEGOTIATE_BANDWIDTH: u8 = 19;
    pub const SET_LATENCY_TOLERANCE: u8 = 20;
    pub const GET_PORT_BANDWIDTH: u8 = 21;
    pub const FORCE_HEADER: u8 = 22;
    pub const NOOP_COMMAND: u8 = 23;
    pub const GET_EXTENDED_PROPERTY: u8 = 24;
    pub const SET_EXTENDED_PROPERTY: u8 = 25;
    pub const TRANSFER_EVENT: u8 = 32;
    pub const COMMAND_COMPLETION_EVENT: u8 = 33;
    pub const PORT_STATUS_CHANGE_EVENT: u8 = 34;
    pub const BANDWIDTH_REQUEST_EVENT: u8 = 35;
    pub const DOORBELL_EVENT: u8 = 36;
    pub const HOST_CONTROLLER_EVENT: u8 = 37;
    pub const DEVICE_NOTIFICATION_EVENT: u8 = 38;
    pub const MFINDEX_WRAP_EVENT: u8 = 39;
}

/// Dword 3 flag bits of transfer TRBs (6.4.1, 6.4.4). Each constructor keeps only the flags its
/// TRB defines.
pub mod flag {
    /// Cycle bit.
    pub const CYCLE: u32 = 1 << 0;
    /// Evaluate next TRB (Normal, Data, Status, Event Data, No Op).
    pub const ENT: u32 = 1 << 1;
    /// Toggle cycle (Link TRB only; same bit as ENT).
    pub const TC: u32 = 1 << 1;
    /// Interrupt on short packet.
    pub const ISP: u32 = 1 << 2;
    /// No snoop.
    pub const NS: u32 = 1 << 3;
    /// Chain: the next TRB belongs to the same TD.
    pub const CH: u32 = 1 << 4;
    /// Interrupt on completion.
    pub const IOC: u32 = 1 << 5;
    /// Immediate data: the buffer pointer field holds up to 8 bytes of data.
    pub const IDT: u32 = 1 << 6;
    /// Block event interrupt.
    pub const BEI: u32 = 1 << 9;
    /// Direction IN (Data Stage, Status Stage; bit 16).
    pub const DIR_IN: u32 = 1 << 16;
}

const TYPE_SHIFT: u32 = 10;
const SLOT_SHIFT: u32 = 24;
const EP_SHIFT: u32 = 16;
const INTR_SHIFT: u32 = 22;

/// Transfer Type of a Setup Stage TRB (6.4.1.2.1, TRT field bits 16..17 of dword 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Trt {
    NoData = 0,
    Out = 2,
    In = 3,
}

impl Trt {
    pub fn for_setup(s: &Setup) -> Trt {
        if s.length == 0 {
            Trt::NoData
        } else if s.is_in() {
            Trt::In
        } else {
            Trt::Out
        }
    }
}

/// A TRB as its four dwords.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trb(pub [u32; 4]);

fn lo(a: u64) -> u32 {
    a as u32
}

fn hi(a: u64) -> u32 {
    (a >> 32) as u32
}

/// Dword 2 of transfer TRBs: transfer length (bits 0..16), TD Size (bits 17..21, saturated at
/// 31), interrupter target (bits 22..31).
fn status(len: u32, td_size: u8, interrupter: u16) -> u32 {
    (len & 0x1ffff) | u32::from(td_size.min(31)) << 17 | intr(interrupter)
}

fn intr(interrupter: u16) -> u32 {
    u32::from(interrupter & 0x3ff) << INTR_SHIFT
}

fn control(trb_type: u8) -> u32 {
    u32::from(trb_type & 0x3f) << TYPE_SHIFT
}

fn slot(slot_id: u8) -> u32 {
    u32::from(slot_id) << SLOT_SHIFT
}

fn endpoint(dci: u8) -> u32 {
    u32::from(dci & 0x1f) << EP_SHIFT
}

impl Trb {
    pub fn trb_type(&self) -> u8 {
        ((self.0[3] >> TYPE_SHIFT) & 0x3f) as u8
    }

    pub fn cycle(&self) -> bool {
        self.0[3] & flag::CYCLE != 0
    }

    pub fn set_cycle(&mut self, c: bool) {
        self.0[3] = (self.0[3] & !flag::CYCLE) | u32::from(c);
    }

    pub fn with_cycle(mut self, c: bool) -> Trb {
        self.set_cycle(c);
        self
    }

    /// The chain bit (bit 4 of dword 3; reserved, so 0, in TRBs that have none).
    pub fn chain(&self) -> bool {
        self.0[3] & flag::CH != 0
    }

    /// Dwords 0..1 as one 64-bit parameter (pointer or immediate data).
    pub fn parameter(&self) -> u64 {
        u64::from(self.0[1]) << 32 | u64::from(self.0[0])
    }

    /// Dword 2 bits 0..16: transfer length of a transfer TRB.
    pub fn transfer_length(&self) -> u32 {
        self.0[2] & 0x1ffff
    }

    /// Dword 2 bits 17..21: TD Size of a transfer TRB.
    pub fn td_size(&self) -> u8 {
        ((self.0[2] >> 17) & 0x1f) as u8
    }

    // ---- Transfer TRBs (6.4.1) ----

    /// Normal TRB (6.4.1.1): `len` bytes at `buffer`. Flags: ENT, ISP, NS, CH, IOC, IDT, BEI.
    pub fn normal(buffer: u64, len: u32, td_size: u8, interrupter: u16, flags: u32) -> Trb {
        let f = flags
            & (flag::ENT | flag::ISP | flag::NS | flag::CH | flag::IOC | flag::IDT | flag::BEI);
        Trb([
            lo(buffer),
            hi(buffer),
            status(len, td_size, interrupter),
            f | control(ty::NORMAL),
        ])
    }

    /// Setup Stage TRB (6.4.1.2.1): the 8 SETUP bytes as immediate data (IDT set, transfer
    /// length 8) and the transfer type derived from the request. Flags: IOC.
    pub fn setup_stage(setup: &Setup, interrupter: u16, flags: u32) -> Trb {
        let b = setup.to_bytes();
        let trt = Trt::for_setup(setup) as u32;
        Trb([
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            8 | intr(interrupter),
            (flags & flag::IOC) | flag::IDT | control(ty::SETUP_STAGE) | trt << 16,
        ])
    }

    /// Data Stage TRB (6.4.1.2.2): the first TRB of a control transfer's data stage.
    /// Flags: ENT, ISP, NS, CH, IOC, IDT.
    pub fn data_stage(
        buffer: u64,
        len: u32,
        td_size: u8,
        dir_in: bool,
        interrupter: u16,
        flags: u32,
    ) -> Trb {
        let f = flags & (flag::ENT | flag::ISP | flag::NS | flag::CH | flag::IOC | flag::IDT);
        let dir = if dir_in { flag::DIR_IN } else { 0 };
        Trb([
            lo(buffer),
            hi(buffer),
            status(len, td_size, interrupter),
            f | dir | control(ty::DATA_STAGE),
        ])
    }

    /// Status Stage TRB (6.4.1.2.3). Its direction is the opposite of the data stage's, and IN
    /// when there is no data stage (USB 2.0 8.5.3); [`Self::status_in`] computes it.
    /// Flags: ENT, CH, IOC.
    pub fn status_stage(dir_in: bool, interrupter: u16, flags: u32) -> Trb {
        let f = flags & (flag::ENT | flag::CH | flag::IOC);
        let dir = if dir_in { flag::DIR_IN } else { 0 };
        Trb([0, 0, intr(interrupter), f | dir | control(ty::STATUS_STAGE)])
    }

    /// Direction of the status stage for `setup`: IN unless the data stage is IN.
    pub fn status_in(setup: &Setup) -> bool {
        !(setup.length > 0 && setup.is_in())
    }

    /// Link TRB (6.4.4.1) to the segment at `target`; `toggle` sets Toggle Cycle (the last
    /// segment of a ring). Flags: CH, IOC.
    pub fn link(target: u64, toggle: bool, interrupter: u16, flags: u32) -> Trb {
        let t = target & !0xf;
        let f = flags & (flag::CH | flag::IOC) | if toggle { flag::TC } else { 0 };
        Trb([lo(t), hi(t), intr(interrupter), f | control(ty::LINK)])
    }

    /// Event Data TRB (6.4.4.2): `data` comes back in a Transfer Event with ED set.
    /// Flags: ENT, CH, IOC, BEI.
    pub fn event_data(data: u64, interrupter: u16, flags: u32) -> Trb {
        let f = flags & (flag::ENT | flag::CH | flag::IOC | flag::BEI);
        Trb([
            lo(data),
            hi(data),
            intr(interrupter),
            f | control(ty::EVENT_DATA),
        ])
    }

    /// No Op transfer TRB (6.4.4.3). Flags: ENT, CH, IOC.
    pub fn noop_transfer(interrupter: u16, flags: u32) -> Trb {
        let f = flags & (flag::ENT | flag::CH | flag::IOC);
        Trb([0, 0, intr(interrupter), f | control(ty::NOOP)])
    }

    // ---- Command TRBs (6.4.3) ----

    /// No Op Command (6.4.3.1).
    pub fn noop_command() -> Trb {
        Trb([0, 0, 0, control(ty::NOOP_COMMAND)])
    }

    /// Enable Slot (6.4.3.2): `slot_type` from the port's Supported Protocol capability (0 for
    /// USB).
    pub fn enable_slot(slot_type: u8) -> Trb {
        Trb([
            0,
            0,
            0,
            control(ty::ENABLE_SLOT) | u32::from(slot_type & 0x1f) << 16,
        ])
    }

    /// Disable Slot (6.4.3.3).
    pub fn disable_slot(slot_id: u8) -> Trb {
        Trb([0, 0, 0, control(ty::DISABLE_SLOT) | slot(slot_id)])
    }

    /// Address Device (6.4.3.4). `block_set_address` (BSR, bit 9) moves the slot to Default
    /// without sending SET_ADDRESS, for devices that need their descriptor read first.
    pub fn address_device(input_context: u64, slot_id: u8, block_set_address: bool) -> Trb {
        let p = input_context & !0xf;
        let bsr = if block_set_address { 1 << 9 } else { 0 };
        Trb([
            lo(p),
            hi(p),
            0,
            control(ty::ADDRESS_DEVICE) | bsr | slot(slot_id),
        ])
    }

    /// Configure Endpoint (6.4.3.5) with the endpoints added/dropped by the input context.
    pub fn configure_endpoint(input_context: u64, slot_id: u8) -> Trb {
        let p = input_context & !0xf;
        Trb([
            lo(p),
            hi(p),
            0,
            control(ty::CONFIGURE_ENDPOINT) | slot(slot_id),
        ])
    }

    /// Configure Endpoint with Deconfigure (DC, bit 9): drops every endpoint but the default
    /// control endpoint; the input context pointer is ignored.
    pub fn deconfigure(slot_id: u8) -> Trb {
        Trb([
            0,
            0,
            0,
            control(ty::CONFIGURE_ENDPOINT) | 1 << 9 | slot(slot_id),
        ])
    }

    /// Evaluate Context (6.4.3.6).
    pub fn evaluate_context(input_context: u64, slot_id: u8) -> Trb {
        let p = input_context & !0xf;
        Trb([
            lo(p),
            hi(p),
            0,
            control(ty::EVALUATE_CONTEXT) | slot(slot_id),
        ])
    }

    /// Reset Endpoint (6.4.3.7) of endpoint `dci`. `transfer_state_preserve` (TSP, bit 9) keeps
    /// the data toggle/sequence number (for a halt caused by the host, not the device).
    pub fn reset_endpoint(slot_id: u8, dci: u8, transfer_state_preserve: bool) -> Trb {
        let tsp = if transfer_state_preserve { 1 << 9 } else { 0 };
        Trb([
            0,
            0,
            0,
            control(ty::RESET_ENDPOINT) | tsp | endpoint(dci) | slot(slot_id),
        ])
    }

    /// Stop Endpoint (6.4.3.8); `suspend` sets SP (bit 23).
    pub fn stop_endpoint(slot_id: u8, dci: u8, suspend: bool) -> Trb {
        let sp = if suspend { 1 << 23 } else { 0 };
        Trb([
            0,
            0,
            0,
            control(ty::STOP_ENDPOINT) | sp | endpoint(dci) | slot(slot_id),
        ])
    }

    /// Set TR Dequeue Pointer (6.4.3.9): `dequeue` (16-byte aligned) with dequeue cycle state
    /// `dcs` (bit 0). `stream`/`sct` (Stream Context Type, bits 1..3) are 0 without streams.
    pub fn set_tr_dequeue(
        slot_id: u8,
        dci: u8,
        dequeue: u64,
        dcs: bool,
        stream: u16,
        sct: u8,
    ) -> Trb {
        let p = (dequeue & !0xf) | u64::from(sct & 7) << 1 | u64::from(dcs);
        Trb([
            lo(p),
            hi(p),
            u32::from(stream) << 16,
            control(ty::SET_TR_DEQUEUE) | endpoint(dci) | slot(slot_id),
        ])
    }

    /// Reset Device (6.4.3.10): back to the Default state, every endpoint but 0 disabled.
    pub fn reset_device(slot_id: u8) -> Trb {
        Trb([0, 0, 0, control(ty::RESET_DEVICE) | slot(slot_id)])
    }
}
