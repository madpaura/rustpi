//! Normal (4-word, 16-byte) descriptors (fact sheet A.7): DES0 status with OWN, DES1 control
//! and buffer sizes, DES2 buffer 1 address, DES3 buffer 2 / next descriptor (unused here: ring
//! mode, one buffer per frame).

/// Bytes per descriptor (ring mode, descriptor skip 0).
pub const DESC_BYTES: usize = 16;
/// Words per descriptor.
pub const DESC_WORDS: usize = 4;
/// Largest buffer size field (11 bits).
pub const MAX_BUF: usize = 2047;
/// Ethernet frame check sequence, included in the received length.
pub const FCS_LEN: usize = 4;
/// An Ethernet header.
pub const ETH_HEADER: usize = 14;

/// DES0 bit 31, both directions: 1 = owned by the DMA.
pub const OWN: u32 = 1 << 31;

// TDES0 status (valid in the descriptor with LS, once OWN is clear).
pub const TX_ES: u32 = 1 << 15;
pub const TX_JT: u32 = 1 << 14;
pub const TX_FF: u32 = 1 << 13;
pub const TX_LOSS_CARRIER: u32 = 1 << 11;
pub const TX_NO_CARRIER: u32 = 1 << 10;
pub const TX_LATE_COLL: u32 = 1 << 9;
pub const TX_EXC_COLL: u32 = 1 << 8;
pub const TX_EXC_DEFER: u32 = 1 << 2;
pub const TX_UF: u32 = 1 << 1;

// TDES1 control.
pub const TX_IC: u32 = 1 << 31;
pub const TX_LS: u32 = 1 << 30;
pub const TX_FS: u32 = 1 << 29;
pub const TX_TER: u32 = 1 << 25;
pub const TX_TCH: u32 = 1 << 24;

// RDES0 status.
pub const RX_AFM: u32 = 1 << 30;
pub const RX_FL_SHIFT: u32 = 16;
pub const RX_FL_MASK: u32 = 0x3FFF << 16;
pub const RX_ES: u32 = 1 << 15;
pub const RX_DESC_ERR: u32 = 1 << 14;
pub const RX_SAF: u32 = 1 << 13;
pub const RX_LE: u32 = 1 << 12;
pub const RX_OE: u32 = 1 << 11;
pub const RX_FS: u32 = 1 << 9;
pub const RX_LS: u32 = 1 << 8;
pub const RX_GIANT: u32 = 1 << 7;
pub const RX_LATE_COLL: u32 = 1 << 6;
pub const RX_RWT: u32 = 1 << 4;
pub const RX_MII_ERR: u32 = 1 << 3;
pub const RX_DRIBBLE: u32 = 1 << 2;
pub const RX_CE: u32 = 1 << 1;

// RDES1 control.
pub const RX_DIC: u32 = 1 << 31;
pub const RX_RER: u32 = 1 << 25;
pub const RX_RCH: u32 = 1 << 24;

/// TDES1 for one whole frame of `len` bytes in buffer 1 (A.7, `ndesc_prepare_tx_desc`):
/// first and last segment, interrupt on completion if `ic`, end of ring on the last descriptor.
/// Lengths above 2047 are cut to the field (the caller never asks for that).
pub const fn tx_control(len: usize, end_of_ring: bool, ic: bool) -> u32 {
    let len = if len > MAX_BUF { MAX_BUF } else { len };
    TX_LS
        | TX_FS
        | if ic { TX_IC } else { 0 }
        | if end_of_ring { TX_TER } else { 0 }
        | len as u32
}

/// RDES1 for a receive buffer of `size` bytes, end of ring on the last descriptor.
pub const fn rx_control(size: usize, end_of_ring: bool) -> u32 {
    let size = if size > MAX_BUF { MAX_BUF } else { size };
    let end = if end_of_ring { RX_RER } else { 0 };
    end | size as u32
}

/// A transmit error kind (from TDES0 with ES set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxError {
    Underflow,
    NoCarrier,
    LossOfCarrier,
    LateCollision,
    ExcessiveCollisions,
    ExcessiveDeferral,
    Jabber,
    Flushed,
    Other,
}

/// TDES0 of a completed descriptor: `Ok` or the first error kind it reports.
pub fn tx_result(tdes0: u32) -> Result<(), TxError> {
    if tdes0 & TX_ES == 0 {
        return Ok(());
    }
    Err(if tdes0 & TX_UF != 0 {
        TxError::Underflow
    } else if tdes0 & TX_NO_CARRIER != 0 {
        TxError::NoCarrier
    } else if tdes0 & TX_LOSS_CARRIER != 0 {
        TxError::LossOfCarrier
    } else if tdes0 & TX_LATE_COLL != 0 {
        TxError::LateCollision
    } else if tdes0 & TX_EXC_COLL != 0 {
        TxError::ExcessiveCollisions
    } else if tdes0 & TX_EXC_DEFER != 0 {
        TxError::ExcessiveDeferral
    } else if tdes0 & TX_JT != 0 {
        TxError::Jabber
    } else if tdes0 & TX_FF != 0 {
        TxError::Flushed
    } else {
        TxError::Other
    })
}

/// A receive error kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxError {
    /// CRC error (RDES0 bit 1): with a good link, the first sign of wrong RGMII RX timing.
    Crc,
    /// Overflow in the MAC's receive FIFO (bit 11).
    Overflow,
    /// Length/type field does not match (bit 12).
    Length,
    /// Receive (MII) error signalled by the PHY (bit 3).
    Mii,
    /// Giant frame (bit 7, without checksum offload).
    Giant,
    /// Receive watchdog timeout (bit 4).
    Watchdog,
    LateCollision,
    /// Descriptor error (bit 14): the frame did not fit the buffers given.
    Descriptor,
    /// Shorter than an Ethernet header plus FCS.
    Runt,
    /// Longer than the buffer it is said to be in (never handed on).
    TooLong,
    /// Error summary without a known cause.
    Other,
}

/// What a receive descriptor the DMA handed back holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rx {
    /// A whole good frame: `len` bytes from the start of the buffer, FCS excluded.
    Frame { len: usize },
    /// A whole frame with an error.
    Error(RxError),
    /// One piece of a frame spread over several descriptors (larger than the buffer: never
    /// expected with an MTU-1500 link and 1536-byte buffers); `last` on its final piece.
    Fragment { last: bool },
}

/// The frame length RDES0 reports (FCS included; valid with LS).
pub fn rx_frame_len(rdes0: u32) -> usize {
    ((rdes0 & RX_FL_MASK) >> RX_FL_SHIFT) as usize
}

/// Classifies RDES0 of a descriptor whose OWN bit is clear, for a buffer of `buf` bytes.
pub fn rx_classify(rdes0: u32, buf: usize) -> Rx {
    let (fs, ls) = (rdes0 & RX_FS != 0, rdes0 & RX_LS != 0);
    if !(fs && ls) {
        return Rx::Fragment { last: ls };
    }
    if rdes0 & RX_ES != 0 {
        let kind = if rdes0 & RX_OE != 0 {
            RxError::Overflow
        } else if rdes0 & RX_CE != 0 {
            RxError::Crc
        } else if rdes0 & RX_MII_ERR != 0 {
            RxError::Mii
        } else if rdes0 & RX_LE != 0 {
            RxError::Length
        } else if rdes0 & RX_GIANT != 0 {
            RxError::Giant
        } else if rdes0 & RX_RWT != 0 {
            RxError::Watchdog
        } else if rdes0 & RX_LATE_COLL != 0 {
            RxError::LateCollision
        } else if rdes0 & RX_DESC_ERR != 0 {
            RxError::Descriptor
        } else {
            RxError::Other
        };
        return Rx::Error(kind);
    }
    let fl = rx_frame_len(rdes0);
    if fl < ETH_HEADER + FCS_LEN {
        return Rx::Error(RxError::Runt);
    }
    if fl > buf {
        return Rx::Error(RxError::TooLong);
    }
    Rx::Frame { len: fl - FCS_LEN }
}
