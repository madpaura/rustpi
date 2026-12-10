//! PORTSC (5.4.8), port speed IDs (7.2.2.1.1) and port link states.
//!
//! PORTSC mixes four kinds of bits (5.4.8, Table 5-27):
//! - read-only status (CCS, OCA, Port Speed, CAS, DR): writes are ignored;
//! - write-1-to-clear (PED and the seven change bits CSC..CEC): writing back a 1 that was read
//!   *clears* it, and for PED that means **disabling the port**;
//! - write-1-to-set actions (PR, WPR): writing back a 1 starts a reset;
//! - read/write state that must be written back as read (PP, PIC, the wake enables WCE/WDE/WOE;
//!   PLS is written only together with LWS).
//!
//! So the value read must never be written back as is. Every write here starts from
//! [`neutral`]: the RW state bits kept, every RW1C/RW1S bit zero, then exactly the bits of the
//! intended action added.

/// Current connect status (RO).
pub const CCS: u32 = 1 << 0;
/// Port enabled/disabled (RW1CS: writing 1 *disables* the port; only the controller enables).
pub const PED: u32 = 1 << 1;
/// Over-current active (RO).
pub const OCA: u32 = 1 << 3;
/// Port reset (RW1S): write 1 to reset (USB 2 ports; for USB 3 a hot reset); reads 1 while the
/// reset is in progress.
pub const PR: u32 = 1 << 4;
/// Port link state, bits 5..8 (RWS, written only with LWS).
pub const PLS_SHIFT: u32 = 5;
pub const PLS_MASK: u32 = 0xf << PLS_SHIFT;
/// Port power (RWS).
pub const PP: u32 = 1 << 9;
/// Port speed, bits 10..13 (ROS).
pub const SPEED_SHIFT: u32 = 10;
pub const SPEED_MASK: u32 = 0xf << SPEED_SHIFT;
/// Port indicator control, bits 14..15 (RWS).
pub const PIC_MASK: u32 = 3 << 14;
/// Port link state write strobe (RW, reads 0).
pub const LWS: u32 = 1 << 16;
/// Connect status change (RW1CS).
pub const CSC: u32 = 1 << 17;
/// Port enabled/disabled change (RW1CS).
pub const PEC: u32 = 1 << 18;
/// Warm port reset change (RW1CS; USB 3 only).
pub const WRC: u32 = 1 << 19;
/// Over-current change (RW1CS).
pub const OCC: u32 = 1 << 20;
/// Port reset change (RW1CS).
pub const PRC: u32 = 1 << 21;
/// Port link state change (RW1CS).
pub const PLC: u32 = 1 << 22;
/// Port config error change (RW1CS; USB 3 only).
pub const CEC: u32 = 1 << 23;
/// Cold attach status (RO).
pub const CAS: u32 = 1 << 24;
/// Wake on connect enable (RWS).
pub const WCE: u32 = 1 << 25;
/// Wake on disconnect enable (RWS).
pub const WDE: u32 = 1 << 26;
/// Wake on over-current enable (RWS).
pub const WOE: u32 = 1 << 27;
/// Device removable (RO).
pub const DR: u32 = 1 << 30;
/// Warm port reset (RW1S; USB 3 only).
pub const WPR: u32 = 1 << 31;

/// All change bits.
pub const CHANGE_MASK: u32 = CSC | PEC | WRC | OCC | PRC | PLC | CEC;
/// The bits a write must carry over from the value read so as not to change them.
pub const PRESERVE_MASK: u32 = PLS_MASK | PP | PIC_MASK | WCE | WDE | WOE;

/// The value to write that changes nothing: only the RW state bits of `read` (PLS is ignored
/// by the controller without LWS, but writing back what was read is what software is asked to
/// do with RWS bits).
pub fn neutral(read: u32) -> u32 {
    read & PRESERVE_MASK
}

/// Acknowledges exactly the change bits in `changes` (others in `changes` are ignored).
pub fn ack(read: u32, changes: u32) -> u32 {
    neutral(read) | (changes & CHANGE_MASK)
}

/// Acknowledges every change bit set in `read`.
pub fn ack_all(read: u32) -> u32 {
    ack(read, read)
}

/// Starts a port reset (PR). On a USB 2 port this is what enables the port once it completes
/// (PRC set, PED set); a USB 3 port enables itself after link training and needs no reset.
pub fn reset(read: u32) -> u32 {
    neutral(read) | PR
}

/// Starts a warm port reset (WPR, USB 3 ports only), the recovery for a link stuck in
/// SS.Inactive or Compliance Mode.
pub fn warm_reset(read: u32) -> u32 {
    neutral(read) | WPR
}

/// Powers the port on (meaningful when HCCPARAMS1.PPC is set).
pub fn power_on(read: u32) -> u32 {
    neutral(read) | PP
}

/// Powers the port off.
pub fn power_off(read: u32) -> u32 {
    neutral(read) & !PP
}

/// Disables the port (writes 1 to PED, which is how software disables a port).
pub fn disable(read: u32) -> u32 {
    neutral(read) | PED
}

/// Requests a link state transition (PLS with LWS), e.g. U3 to suspend or U0 to resume.
pub fn set_link_state(read: u32, state: LinkState) -> u32 {
    (neutral(read) & !PLS_MASK) | (u32::from(state as u8) << PLS_SHIFT) | LWS
}

/// Sets the three wake enables (WCE, WDE, WOE).
pub fn set_wake(read: u32, connect: bool, disconnect: bool, over_current: bool) -> u32 {
    let mut v = neutral(read) & !(WCE | WDE | WOE);
    if connect {
        v |= WCE;
    }
    if disconnect {
        v |= WDE;
    }
    if over_current {
        v |= WOE;
    }
    v
}

/// Port link states (PLS, 5.4.8 Table 5-27 PLS field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LinkState {
    U0 = 0,
    U1 = 1,
    U2 = 2,
    /// Suspended (U3).
    U3 = 3,
    Disabled = 4,
    RxDetect = 5,
    /// SS.Inactive: needs a warm reset.
    Inactive = 6,
    Polling = 7,
    Recovery = 8,
    HotReset = 9,
    ComplianceMode = 10,
    TestMode = 11,
    Resume = 15,
}

impl LinkState {
    pub fn from_raw(v: u8) -> Option<LinkState> {
        Some(match v {
            0 => LinkState::U0,
            1 => LinkState::U1,
            2 => LinkState::U2,
            3 => LinkState::U3,
            4 => LinkState::Disabled,
            5 => LinkState::RxDetect,
            6 => LinkState::Inactive,
            7 => LinkState::Polling,
            8 => LinkState::Recovery,
            9 => LinkState::HotReset,
            10 => LinkState::ComplianceMode,
            11 => LinkState::TestMode,
            15 => LinkState::Resume,
            _ => return None,
        })
    }
}

/// A PORTSC value as read, with its fields named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortSc(pub u32);

impl PortSc {
    pub fn connected(self) -> bool {
        self.0 & CCS != 0
    }
    pub fn enabled(self) -> bool {
        self.0 & PED != 0
    }
    pub fn over_current(self) -> bool {
        self.0 & OCA != 0
    }
    /// A (hot) reset is in progress.
    pub fn resetting(self) -> bool {
        self.0 & PR != 0
    }
    pub fn powered(self) -> bool {
        self.0 & PP != 0
    }
    pub fn link_state_raw(self) -> u8 {
        ((self.0 & PLS_MASK) >> PLS_SHIFT) as u8
    }
    pub fn link_state(self) -> Option<LinkState> {
        LinkState::from_raw(self.link_state_raw())
    }
    /// Port speed ID (protocol speed ID value); meaningful once the port is enabled.
    pub fn speed(self) -> PortSpeed {
        PortSpeed(((self.0 & SPEED_MASK) >> SPEED_SHIFT) as u8)
    }
    /// The change bits that are set (a subset of [`CHANGE_MASK`]).
    pub fn changes(self) -> u32 {
        self.0 & CHANGE_MASK
    }
    pub fn connect_changed(self) -> bool {
        self.0 & CSC != 0
    }
    pub fn enable_changed(self) -> bool {
        self.0 & PEC != 0
    }
    pub fn warm_reset_changed(self) -> bool {
        self.0 & WRC != 0
    }
    pub fn over_current_changed(self) -> bool {
        self.0 & OCC != 0
    }
    pub fn reset_changed(self) -> bool {
        self.0 & PRC != 0
    }
    pub fn link_state_changed(self) -> bool {
        self.0 & PLC != 0
    }
    pub fn config_error_changed(self) -> bool {
        self.0 & CEC != 0
    }
    pub fn cold_attach(self) -> bool {
        self.0 & CAS != 0
    }
    pub fn removable(self) -> bool {
        self.0 & DR == 0
    }
}

/// The speed classes that matter to the driver's arithmetic (interval encoding, packet sizes).
/// SuperSpeedPlus (any Gen/lane count) is `Super`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpeedClass {
    Low,
    Full,
    High,
    Super,
}

/// A protocol speed ID value (PSIV) as found in PORTSC.Port Speed and the Slot Context's Speed
/// field. The named constants are the default mapping (7.2.2.1.1, Table 7-13) that applies when
/// the port's Supported Protocol capability defines no PSIs (PSIC = 0); otherwise use
/// [`super::extcap::SupportedProtocol::speed_class`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortSpeed(pub u8);

impl PortSpeed {
    pub const UNDEFINED: PortSpeed = PortSpeed(0);
    pub const FULL: PortSpeed = PortSpeed(1);
    pub const LOW: PortSpeed = PortSpeed(2);
    pub const HIGH: PortSpeed = PortSpeed(3);
    /// SuperSpeed Gen1 x1 (5 Gb/s).
    pub const SUPER: PortSpeed = PortSpeed(4);
    /// SuperSpeedPlus Gen2 x1 (10 Gb/s).
    pub const SUPER_PLUS: PortSpeed = PortSpeed(5);
    /// SuperSpeedPlus Gen1 x2 (10 Gb/s).
    pub const SUPER_PLUS_GEN1X2: PortSpeed = PortSpeed(6);
    /// SuperSpeedPlus Gen2 x2 (20 Gb/s).
    pub const SUPER_PLUS_GEN2X2: PortSpeed = PortSpeed(7);

    /// Class under the default mapping; `None` for 0 and IDs above 7.
    pub fn class(self) -> Option<SpeedClass> {
        Some(match self.0 {
            1 => SpeedClass::Full,
            2 => SpeedClass::Low,
            3 => SpeedClass::High,
            4..=7 => SpeedClass::Super,
            _ => return None,
        })
    }
}

impl SpeedClass {
    /// Endpoint 0's max packet size to start enumeration with (USB 2.0 5.5.3, USB 3.2 9.6.6):
    /// exact for low, high and SuperSpeed; for full speed 64 is a guess the device descriptor's
    /// `bMaxPacketSize0` corrects (8, 16, 32 or 64), with an Evaluate Context command.
    pub fn default_max_packet0(self) -> u16 {
        match self {
            SpeedClass::Low => 8,
            SpeedClass::Full | SpeedClass::High => 64,
            SpeedClass::Super => 512,
        }
    }

    /// The control endpoint max packet size from a device descriptor's `bMaxPacketSize0`: for
    /// SuperSpeed it is an exponent (USB 3.2 9.6.1: 9 means 2^9 = 512).
    pub fn max_packet0(self, b_max_packet_size0: u8) -> u16 {
        match self {
            SpeedClass::Super if b_max_packet_size0 < 16 => 1 << b_max_packet_size0,
            SpeedClass::Super => 512,
            _ => u16::from(b_max_packet_size0),
        }
    }
}
