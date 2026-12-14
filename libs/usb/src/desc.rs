//! Standard, configuration and hub descriptors, and hub port status.
//!
//! Parsers take the raw bytes as read from the wire. A device is free to lie about lengths, so
//! every walk is bounded by the slice and by `bLength`, and nothing indexes without a check.

use crate::setup::desc_type;

/// Device/interface class codes the stack cares about.
pub mod class {
    pub const HID: u8 = 3;
    pub const HUB: u8 = 9;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Low,
    Full,
    High,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescError {
    /// Fewer bytes than the descriptor needs.
    Short,
    /// `bLength` is impossible (too small for the type, or runs past the data).
    BadLength,
    /// `bDescriptorType` is not the expected one.
    BadType,
    /// Reserved: more items than the fixed capacity (currently surplus is ignored instead).
    TooMany,
}

fn le16(b: &[u8], at: usize) -> u16 {
    let lo = b.get(at).copied().unwrap_or(0);
    let hi = b.get(at + 1).copied().unwrap_or(0);
    u16::from_le_bytes([lo, hi])
}

/// Checks the common `bLength`/`bDescriptorType` header against a minimum size.
fn check(b: &[u8], min: usize, ty: u8) -> Result<(), DescError> {
    if b.len() < 2 {
        return Err(DescError::Short);
    }
    if b[1] != ty {
        return Err(DescError::BadType);
    }
    if usize::from(b[0]) < min {
        return Err(DescError::BadLength);
    }
    if b.len() < min {
        return Err(DescError::Short);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceDescriptor {
    pub usb: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub max_packet0: u8,
    pub vendor: u16,
    pub product: u16,
    pub release: u16,
    pub num_configurations: u8,
}

impl DeviceDescriptor {
    pub fn parse(b: &[u8]) -> Result<Self, DescError> {
        check(b, 18, desc_type::DEVICE)?;
        Ok(DeviceDescriptor {
            usb: le16(b, 2),
            class: b[4],
            subclass: b[5],
            protocol: b[6],
            max_packet0: b[7],
            vendor: le16(b, 8),
            product: le16(b, 10),
            release: le16(b, 12),
            num_configurations: b[17],
        })
    }

    /// `bMaxPacketSize0` from the first 8 bytes: enumeration reads only those before the address
    /// is assigned, because the real endpoint-0 packet size is not yet known.
    pub fn max_packet0(b: &[u8]) -> Option<u8> {
        if b.len() >= 8 && b[1] == desc_type::DEVICE {
            Some(b[7])
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferType {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

/// `bDescriptorType` of the SuperSpeed Endpoint Companion descriptor (USB 3.2 section 9.6.7).
pub const SS_ENDPOINT_COMPANION: u8 = 0x30;

/// SuperSpeed Endpoint Companion descriptor (USB 3.2 section 9.6.7, Table 9-27): follows every
/// endpoint descriptor of a SuperSpeed configuration and carries what the xHCI endpoint context
/// needs beyond the endpoint descriptor (burst, streams/mult, bytes per service interval).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SsEndpointCompanion {
    /// `bMaxBurst`: packets per burst minus one (0..15).
    pub max_burst: u8,
    /// `bmAttributes`: bulk: bits 0..4 MaxStreams; isochronous: bits 0..1 Mult, bit 7 SSP
    /// isochronous companion follows.
    pub attributes: u8,
    /// `wBytesPerInterval`: bytes per service interval of a periodic endpoint.
    pub bytes_per_interval: u16,
}

impl SsEndpointCompanion {
    pub fn parse(b: &[u8]) -> Result<Self, DescError> {
        check(b, 6, SS_ENDPOINT_COMPANION)?;
        Ok(SsEndpointCompanion {
            max_burst: b[2],
            attributes: b[3],
            bytes_per_interval: le16(b, 4),
        })
    }

    /// Isochronous `Mult` (bits 0..1): bursts per service interval minus one.
    pub fn mult(&self) -> u8 {
        self.attributes & 3
    }

    /// Bulk `MaxStreams` (bits 0..4): log2 of the number of streams (0 = no streams).
    pub fn max_streams_exp(&self) -> u8 {
        self.attributes & 0x1f
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    pub transfer: TransferType,
    /// Bits 0..10 of `wMaxPacketSize` (the high bits are the high-speed transaction count).
    pub max_packet: u16,
    pub interval: u8,
    /// Bits 11..12 of `wMaxPacketSize`: additional transactions per microframe of a high-speed
    /// periodic endpoint (0..2; 3 is reserved and kept as read).
    pub extra_transactions: u8,
    /// The SuperSpeed Endpoint Companion descriptor that followed this endpoint, if any.
    pub companion: Option<SsEndpointCompanion>,
}

impl Endpoint {
    pub fn number(&self) -> u8 {
        self.address & 0x0f
    }

    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub number: u8,
    pub alternate: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: [Option<Endpoint>; 4],
    /// Length of the first report descriptor announced by the HID class descriptor.
    pub hid_report_len: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub total_length: u16,
    pub attributes: u8,
    pub max_power_2ma: u8,
    pub interfaces: [Option<Interface>; 8],
}

impl Configuration {
    /// `wTotalLength` from the 9-byte header, so the caller can fetch the whole blob.
    pub fn total_length(header: &[u8]) -> Option<u16> {
        if header.len() >= 9 && header[1] == desc_type::CONFIGURATION {
            Some(le16(header, 2))
        } else {
            None
        }
    }

    /// Parses the whole configuration blob. Only alternate setting 0 is kept (the HID devices we
    /// drive have no others); interfaces/endpoints beyond the fixed capacity and unknown
    /// descriptors are skipped rather than rejected, so odd devices still enumerate.
    pub fn parse(b: &[u8]) -> Result<Self, DescError> {
        check(b, 9, desc_type::CONFIGURATION)?;
        let total_length = le16(b, 2);
        let total = usize::from(total_length);
        if total < usize::from(b[0]) {
            return Err(DescError::BadLength);
        }
        if b.len() < total {
            return Err(DescError::Short);
        }
        let mut cfg = Configuration {
            value: b[5],
            total_length,
            attributes: b[7],
            max_power_2ma: b[8],
            interfaces: [None; 8],
        };
        let body = &b[..total];
        let mut pos = usize::from(b[0]);
        // Slot of the interface (alt 0) that following endpoint/HID descriptors belong to.
        let mut cur: Option<usize> = None;
        // (interface slot, endpoint slot) of the endpoint just stored, which a SuperSpeed
        // companion descriptor right after it describes. Any other descriptor in between, or an
        // endpoint that was not stored, breaks the link so a companion never lands on the wrong
        // endpoint.
        let mut last_ep: Option<(usize, usize)> = None;
        while pos < body.len() {
            let rest = &body[pos..];
            let len = usize::from(rest[0]);
            if rest.len() < 2 || len < 2 || len > rest.len() {
                return Err(DescError::BadLength);
            }
            let d = &rest[..len];
            let companion_of = last_ep.take();
            match d[1] {
                desc_type::INTERFACE if len >= 9 => {
                    cur = None;
                    let dup = cfg.interfaces.iter().flatten().any(|i| i.number == d[2]);
                    if d[3] == 0
                        && !dup
                        && let Some(slot) = cfg.interfaces.iter().position(|i| i.is_none())
                    {
                        cfg.interfaces[slot] = Some(Interface {
                            number: d[2],
                            alternate: d[3],
                            class: d[5],
                            subclass: d[6],
                            protocol: d[7],
                            endpoints: [None; 4],
                            hid_report_len: None,
                        });
                        cur = Some(slot);
                    }
                }
                desc_type::ENDPOINT if len >= 7 => {
                    let iface = cur.and_then(|s| cfg.interfaces[s].as_mut().map(|i| (s, i)));
                    if let Some((s, i)) = iface
                        && let Some(e) = i.endpoints.iter().position(|e| e.is_none())
                    {
                        let transfer = match d[3] & 3 {
                            0 => TransferType::Control,
                            1 => TransferType::Isochronous,
                            2 => TransferType::Bulk,
                            _ => TransferType::Interrupt,
                        };
                        i.endpoints[e] = Some(Endpoint {
                            address: d[2],
                            transfer,
                            max_packet: le16(d, 4) & 0x7ff,
                            interval: d[6],
                            extra_transactions: ((le16(d, 4) >> 11) & 3) as u8,
                            companion: None,
                        });
                        last_ep = Some((s, e));
                    }
                }
                SS_ENDPOINT_COMPANION => {
                    if let Some((s, e)) = companion_of
                        && let Ok(c) = SsEndpointCompanion::parse(d)
                        && let Some(Some(i)) = cfg.interfaces.get_mut(s)
                        && let Some(Some(ep)) = i.endpoints.get_mut(e)
                    {
                        ep.companion = Some(c);
                    }
                }
                desc_type::HID if len >= 9 => {
                    if let Some(i) = cur.and_then(|s| cfg.interfaces[s].as_mut()) {
                        // bNumDescriptors (class descriptor type, length) pairs from byte 6.
                        let n = usize::from(d[5]);
                        let mut at = 6;
                        for _ in 0..n {
                            if at + 3 > d.len() {
                                break;
                            }
                            if d[at] == desc_type::HID_REPORT {
                                i.hid_report_len = Some(le16(d, at + 1));
                                break;
                            }
                            at += 3;
                        }
                    }
                }
                _ => {}
            }
            pos += len;
        }
        Ok(cfg)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubDescriptor {
    pub ports: u8,
    pub characteristics: u16,
    pub power_on_to_good_2ms: u8,
    /// DeviceRemovable for ports 1..15 (bit n = port n; bit 0 is reserved and cleared).
    pub removable: u16,
}

impl HubDescriptor {
    pub fn parse(b: &[u8]) -> Result<Self, DescError> {
        check(b, 7, desc_type::HUB)?;
        let len = usize::from(b[0]).min(b.len());
        // DeviceRemovable follows the fixed part; take what the descriptor really contains.
        let byte = |i: usize| if i < len { u16::from(b[i]) } else { 0 };
        let removable = (byte(7) | byte(8) << 8) & !1;
        Ok(HubDescriptor {
            ports: b[2],
            characteristics: le16(b, 3),
            power_on_to_good_2ms: b[5],
            removable,
        })
    }

    /// Transaction-translator think time in full-speed bit times (8, 16, 24 or 32), from
    /// `wHubCharacteristics` bits 5..6.
    pub fn tt_think_time_bits(&self) -> u8 {
        (((self.characteristics >> 5) & 3) as u8 + 1) * 8
    }
}

/// The SuperSpeed hub descriptor (USB 3.2 10.15.2.1): the fields a host needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SsHubDescriptor {
    pub ports: u8,
    pub characteristics: u16,
    pub power_on_to_good_2ms: u8,
    /// DeviceRemovable for ports 1..15 (bit n = port n).
    pub removable: u16,
}

impl SsHubDescriptor {
    pub fn parse(b: &[u8]) -> Result<Self, DescError> {
        check(b, 12, desc_type::SS_HUB)?;
        // A SuperSpeed hub has at most 15 downstream ports.
        if b[2] == 0 || b[2] > 15 {
            return Err(DescError::BadLength);
        }
        Ok(SsHubDescriptor {
            ports: b[2],
            characteristics: le16(b, 3),
            power_on_to_good_2ms: b[5],
            removable: le16(b, 10) & !1,
        })
    }
}

/// A SuperSpeed hub port's link state (`wPortStatus` bits 5..8, USB 3.2 table 10-13).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    U0,
    U1,
    U2,
    U3,
    Disabled,
    RxDetect,
    Inactive,
    Polling,
    Recovery,
    HotReset,
    Compliance,
    Loopback,
    Other(u8),
}

/// `GET_STATUS` of a SuperSpeed hub's port (USB 3.2 10.16.2.6.1): a different layout from a
/// USB 2 hub's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SsPortStatus {
    pub status: u16,
    pub change: u16,
}

impl SsPortStatus {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 4 {
            return None;
        }
        Some(SsPortStatus {
            status: le16(b, 0),
            change: le16(b, 2),
        })
    }

    pub fn connected(&self) -> bool {
        self.status & 1 != 0
    }
    pub fn enabled(&self) -> bool {
        self.status & 2 != 0
    }
    pub fn over_current(&self) -> bool {
        self.status & 8 != 0
    }
    pub fn resetting(&self) -> bool {
        self.status & 0x10 != 0
    }
    pub fn powered(&self) -> bool {
        self.status & 0x200 != 0
    }
    pub fn link_state(&self) -> LinkState {
        match (self.status >> 5) & 0xf {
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
            0xa => LinkState::Compliance,
            0xb => LinkState::Loopback,
            x => LinkState::Other(x as u8),
        }
    }
    /// The link failed and only a warm reset brings it back.
    pub fn needs_warm_reset(&self) -> bool {
        matches!(
            self.link_state(),
            LinkState::Inactive | LinkState::Compliance
        )
    }

    pub fn connection_changed(&self) -> bool {
        self.change & 1 != 0
    }
    pub fn over_current_changed(&self) -> bool {
        self.change & 8 != 0
    }
    pub fn reset_changed(&self) -> bool {
        self.change & 0x10 != 0
    }
    pub fn warm_reset_changed(&self) -> bool {
        self.change & 0x20 != 0
    }
    pub fn link_state_changed(&self) -> bool {
        self.change & 0x40 != 0
    }
    pub fn config_error_changed(&self) -> bool {
        self.change & 0x80 != 0
    }
}

/// `GET_STATUS` result for a hub port: current status and the change bits to acknowledge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PortStatus {
    pub status: u16,
    pub change: u16,
}

impl PortStatus {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 4 {
            return None;
        }
        Some(PortStatus {
            status: le16(b, 0),
            change: le16(b, 2),
        })
    }

    pub fn connected(&self) -> bool {
        self.status & 1 != 0
    }
    pub fn enabled(&self) -> bool {
        self.status & 2 != 0
    }
    pub fn over_current(&self) -> bool {
        self.status & 8 != 0
    }
    pub fn resetting(&self) -> bool {
        self.status & 0x10 != 0
    }
    pub fn powered(&self) -> bool {
        self.status & 0x100 != 0
    }

    pub fn speed(&self) -> Speed {
        if self.status & 0x200 != 0 {
            Speed::Low
        } else if self.status & 0x400 != 0 {
            Speed::High
        } else {
            Speed::Full
        }
    }

    pub fn connection_changed(&self) -> bool {
        self.change & 1 != 0
    }
    pub fn enable_changed(&self) -> bool {
        self.change & 2 != 0
    }
    pub fn over_current_changed(&self) -> bool {
        self.change & 8 != 0
    }
    pub fn reset_changed(&self) -> bool {
        self.change & 0x10 != 0
    }
}
