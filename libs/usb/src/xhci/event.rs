//! Event TRBs (6.4.2) and completion codes (6.4.5).

use super::trb::{Trb, ty};

/// A completion code (6.4.5, Table 6-90). Kept as the raw byte so vendor and future codes
/// survive decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionCode(pub u8);

impl CompletionCode {
    pub const INVALID: Self = Self(0);
    pub const SUCCESS: Self = Self(1);
    pub const DATA_BUFFER_ERROR: Self = Self(2);
    pub const BABBLE_DETECTED: Self = Self(3);
    pub const USB_TRANSACTION_ERROR: Self = Self(4);
    pub const TRB_ERROR: Self = Self(5);
    pub const STALL_ERROR: Self = Self(6);
    pub const RESOURCE_ERROR: Self = Self(7);
    pub const BANDWIDTH_ERROR: Self = Self(8);
    pub const NO_SLOTS_AVAILABLE: Self = Self(9);
    pub const INVALID_STREAM_TYPE: Self = Self(10);
    pub const SLOT_NOT_ENABLED: Self = Self(11);
    pub const ENDPOINT_NOT_ENABLED: Self = Self(12);
    pub const SHORT_PACKET: Self = Self(13);
    pub const RING_UNDERRUN: Self = Self(14);
    pub const RING_OVERRUN: Self = Self(15);
    pub const VF_EVENT_RING_FULL: Self = Self(16);
    pub const PARAMETER_ERROR: Self = Self(17);
    pub const BANDWIDTH_OVERRUN: Self = Self(18);
    pub const CONTEXT_STATE_ERROR: Self = Self(19);
    pub const NO_PING_RESPONSE: Self = Self(20);
    pub const EVENT_RING_FULL: Self = Self(21);
    pub const INCOMPATIBLE_DEVICE: Self = Self(22);
    pub const MISSED_SERVICE: Self = Self(23);
    pub const COMMAND_RING_STOPPED: Self = Self(24);
    pub const COMMAND_ABORTED: Self = Self(25);
    pub const STOPPED: Self = Self(26);
    pub const STOPPED_LENGTH_INVALID: Self = Self(27);
    pub const STOPPED_SHORT_PACKET: Self = Self(28);
    pub const MAX_EXIT_LATENCY_TOO_LARGE: Self = Self(29);
    pub const ISOCH_BUFFER_OVERRUN: Self = Self(31);
    pub const EVENT_LOST: Self = Self(32);
    pub const UNDEFINED_ERROR: Self = Self(33);
    pub const INVALID_STREAM_ID: Self = Self(34);
    pub const SECONDARY_BANDWIDTH_ERROR: Self = Self(35);
    pub const SPLIT_TRANSACTION_ERROR: Self = Self(36);

    /// The specification's name, for logs.
    pub fn name(self) -> &'static str {
        match self.0 {
            0 => "invalid",
            1 => "success",
            2 => "data buffer error",
            3 => "babble detected",
            4 => "USB transaction error",
            5 => "TRB error",
            6 => "stall error",
            7 => "resource error",
            8 => "bandwidth error",
            9 => "no slots available",
            10 => "invalid stream type",
            11 => "slot not enabled",
            12 => "endpoint not enabled",
            13 => "short packet",
            14 => "ring underrun",
            15 => "ring overrun",
            16 => "VF event ring full",
            17 => "parameter error",
            18 => "bandwidth overrun",
            19 => "context state error",
            20 => "no ping response",
            21 => "event ring full",
            22 => "incompatible device",
            23 => "missed service",
            24 => "command ring stopped",
            25 => "command aborted",
            26 => "stopped",
            27 => "stopped - length invalid",
            28 => "stopped - short packet",
            29 => "max exit latency too large",
            31 => "isoch buffer overrun",
            32 => "event lost",
            33 => "undefined error",
            34 => "invalid stream ID",
            35 => "secondary bandwidth error",
            36 => "split transaction error",
            192..=223 => "vendor-defined error",
            224..=255 => "vendor-defined info",
            _ => "reserved",
        }
    }

    /// What the driver should do about a transfer or command that completed with this code.
    pub fn action(self) -> Action {
        match self.0 {
            1 => Action::Done,
            13 => Action::Short,
            6 => Action::Stall,
            // Bus-level trouble: the transfer may succeed if tried again. Babble, transaction
            // and split transaction errors also halt the endpoint (see `halts_endpoint`).
            2 | 3 | 4 | 14 | 15 | 18 | 20 | 23 | 31 | 36 => Action::Retry,
            // The slot or endpoint the TRB was for no longer exists (disconnect raced the
            // transfer), or the device cannot work on this port.
            11 | 12 | 22 => Action::DeviceGone,
            // Our own Stop Endpoint / command abort, not a failure of the transfer.
            24..=28 => Action::Stopped,
            // Out of controller resources or bandwidth: configure less.
            7..=9 | 16 | 21 | 32 | 35 => Action::NoResources,
            // A malformed TRB, context or command: a driver bug.
            _ => Action::Bug,
        }
    }

    /// The endpoint is left Halted (4.10.2: stall, babble, USB transaction error after CErr
    /// retries, split transaction error) and needs a Reset Endpoint command (and a Set TR
    /// Dequeue Pointer past the failed TD) before it runs again. The Endpoint Context's EP
    /// State in the output device context is the authoritative answer.
    pub fn halts_endpoint(self) -> bool {
        matches!(self.0, 3 | 4 | 6 | 36)
    }

    /// The transfer moved data as asked (success or a short packet).
    pub fn is_ok(self) -> bool {
        matches!(self.0, 1 | 13)
    }
}

/// How a completion code is handled, coarsely (see [`CompletionCode::action`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Success.
    Done,
    /// Success with fewer bytes than asked (residual in the event).
    Short,
    /// The device stalled: protocol error (control) or halted endpoint (others). Reset the
    /// endpoint; for non-control endpoints also CLEAR_FEATURE(ENDPOINT_HALT).
    Stall,
    /// Transient bus error: retry (after resetting the endpoint if it halted); give up after a
    /// few and check the port's connect status.
    Retry,
    /// The slot or endpoint is gone; tear the device down.
    DeviceGone,
    /// Stopped or aborted by the driver itself.
    Stopped,
    /// The controller lacks slots, bandwidth or internal resources.
    NoResources,
    /// Malformed request: a driver bug (or an unknown/vendor code).
    Bug,
}

/// A decoded event TRB (6.4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Transfer Event (6.4.2.1).
    Transfer {
        /// Address of the TRB that caused the event, or with `event_data` the Event Data TRB's
        /// 64-bit data.
        pointer: u64,
        /// Bits 0..23 of dword 2: with `event_data` clear, the bytes *not* transferred by the
        /// TRB at `pointer` (residual); with it set, the bytes transferred by the whole TD so
        /// far (Event Data Transfer Length Accumulator, 4.11.5.2).
        length: u32,
        code: CompletionCode,
        /// Endpoint ID (device context index).
        endpoint: u8,
        slot: u8,
        /// ED (dword 3 bit 2): generated by an Event Data TRB.
        event_data: bool,
    },
    /// Command Completion Event (6.4.2.2).
    CommandCompletion {
        /// Address of the command TRB.
        pointer: u64,
        /// Command completion parameter (bits 0..23 of dword 2).
        parameter: u32,
        code: CompletionCode,
        /// Slot ID (Enable Slot returns the new slot here).
        slot: u8,
        /// Virtual function ID (dword 3 bits 16..23).
        vf: u8,
    },
    /// Port Status Change Event (6.4.2.3): read that port's PORTSC to learn what changed.
    PortStatusChange { port: u8, code: CompletionCode },
    /// Bandwidth Request Event (6.4.2.4).
    BandwidthRequest { slot: u8, code: CompletionCode },
    /// Doorbell Event (6.4.2.5), virtualization only.
    Doorbell {
        reason: u8,
        slot: u8,
        vf: u8,
        code: CompletionCode,
    },
    /// Host Controller Event (6.4.2.6): e.g. Event Ring Full.
    HostController { code: CompletionCode },
    /// Device Notification Event (6.4.2.7).
    DeviceNotification {
        /// Notification type (dword 0 bits 4..7).
        notification: u8,
        /// Device notification data (dword 0 bits 8..31 and dword 1), shifted down.
        data: u64,
        slot: u8,
        code: CompletionCode,
    },
    /// MFINDEX Wrap Event (6.4.2.8).
    MfindexWrap { code: CompletionCode },
    /// Some other TRB type (a bug or a newer controller).
    Unknown { trb_type: u8 },
}

impl Event {
    pub fn decode(t: &Trb) -> Event {
        let w = t.0;
        let code = CompletionCode((w[2] >> 24) as u8);
        let slot = (w[3] >> 24) as u8;
        let pointer = t.parameter();
        match t.trb_type() {
            ty::TRANSFER_EVENT => Event::Transfer {
                pointer,
                length: w[2] & 0xff_ffff,
                code,
                endpoint: ((w[3] >> 16) & 0x1f) as u8,
                slot,
                event_data: w[3] & (1 << 2) != 0,
            },
            ty::COMMAND_COMPLETION_EVENT => Event::CommandCompletion {
                pointer: pointer & !0xf,
                parameter: w[2] & 0xff_ffff,
                code,
                slot,
                vf: (w[3] >> 16) as u8,
            },
            ty::PORT_STATUS_CHANGE_EVENT => Event::PortStatusChange {
                port: (w[0] >> 24) as u8,
                code,
            },
            ty::BANDWIDTH_REQUEST_EVENT => Event::BandwidthRequest { slot, code },
            ty::DOORBELL_EVENT => Event::Doorbell {
                reason: (w[0] & 0x1f) as u8,
                slot,
                vf: (w[3] >> 16) as u8,
                code,
            },
            ty::HOST_CONTROLLER_EVENT => Event::HostController { code },
            ty::DEVICE_NOTIFICATION_EVENT => Event::DeviceNotification {
                notification: ((w[0] >> 4) & 0xf) as u8,
                data: pointer >> 8,
                slot,
                code,
            },
            ty::MFINDEX_WRAP_EVENT => Event::MfindexWrap { code },
            other => Event::Unknown { trb_type: other },
        }
    }
}
