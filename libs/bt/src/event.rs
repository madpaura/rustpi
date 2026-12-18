//! HCI events: what a controller says (Bluetooth Core, Vol 4, Part E, 7.7), and the
//! advertising / extended inquiry response data inside the discovery ones (Core Supplement A).

use crate::{BdAddr, le16};

// Event codes.
pub const INQUIRY_COMPLETE: u8 = 0x01;
pub const INQUIRY_RESULT: u8 = 0x02;
pub const REMOTE_NAME_REQUEST_COMPLETE: u8 = 0x07;
pub const COMMAND_COMPLETE: u8 = 0x0e;
pub const COMMAND_STATUS: u8 = 0x0f;
pub const HARDWARE_ERROR: u8 = 0x10;
pub const INQUIRY_RESULT_RSSI: u8 = 0x22;
pub const EXTENDED_INQUIRY_RESULT: u8 = 0x2f;
pub const LE_META: u8 = 0x3e;
pub const VENDOR: u8 = 0xff;
// LE meta subevents.
pub const LE_ADVERTISING_REPORT: u8 = 0x02;

/// An event packet (H4 type byte removed): code and parameters.
#[derive(Debug, PartialEq, Eq)]
pub struct Event<'a> {
    pub code: u8,
    pub params: &'a [u8],
}

impl<'a> Event<'a> {
    /// From an event packet's bytes (code, length, parameters); `None` if the length does not
    /// match.
    pub fn parse(p: &'a [u8]) -> Option<Self> {
        let (&code, rest) = p.split_first()?;
        let (&len, params) = rest.split_first()?;
        (params.len() == len as usize).then_some(Event { code, params })
    }

    /// Command Complete: (opcode, status, return parameters after the status). A completion
    /// that only returns command credits (opcode 0) has no status: status 0, nothing returned.
    pub fn command_complete(&self) -> Option<(u16, u8, &'a [u8])> {
        if self.code != COMMAND_COMPLETE {
            return None;
        }
        let op = le16(self.params, 1)?;
        match self.params.get(3) {
            Some(&st) => Some((op, st, &self.params[4..])),
            None => Some((op, 0, &[])),
        }
    }

    /// Command Status: (opcode, status).
    pub fn command_status(&self) -> Option<(u16, u8)> {
        if self.code != COMMAND_STATUS {
            return None;
        }
        Some((le16(self.params, 2)?, *self.params.first()?))
    }

    /// The discovered devices this event reports (LE advertising reports, classic inquiry
    /// results), in order. Malformed reports end the iteration.
    pub fn discoveries(&self) -> Discoveries<'a> {
        let (kind, at, count) = match self.code {
            LE_META if self.params.first() == Some(&LE_ADVERTISING_REPORT) => {
                (Kind::Le, 2, self.params.get(1).copied().unwrap_or(0))
            }
            INQUIRY_RESULT => (Kind::Inquiry, 1, self.params.first().copied().unwrap_or(0)),
            INQUIRY_RESULT_RSSI => (
                Kind::InquiryRssi,
                1,
                self.params.first().copied().unwrap_or(0),
            ),
            EXTENDED_INQUIRY_RESULT => {
                (Kind::Extended, 1, self.params.first().copied().unwrap_or(0))
            }
            _ => (Kind::Le, 0, 0),
        };
        Discoveries {
            kind,
            p: self.params,
            at,
            left: count,
        }
    }
}

/// Status codes worth naming in a log.
pub fn status_name(st: u8) -> &'static str {
    match st {
        0x00 => "success",
        0x01 => "unknown command",
        0x02 => "unknown connection",
        0x03 => "hardware failure",
        0x04 => "page timeout",
        0x05 => "authentication failure",
        0x06 => "key missing",
        0x08 => "connection timeout (out of range or asleep)",
        0x0c => "command disallowed",
        0x11 => "unsupported",
        0x12 => "invalid parameters",
        0x13 => "ended by the device",
        0x15 => "ended by the device (powering off)",
        0x16 => "ended by this side",
        0x1f => "unspecified error",
        0x22 => "link-layer response timeout",
        0x3b => "unacceptable connection parameters",
        0x3e => "connection failed to be established",
        _ => "error",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Le,
    Inquiry,
    InquiryRssi,
    Extended,
}

/// A device seen while scanning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Discovery<'a> {
    pub addr: BdAddr,
    /// LE: 0 public, 1 random (2/3: resolved identities). Classic: always 0.
    pub addr_type: u8,
    /// LE only: 0 connectable advertising, 1 directed, 2 scannable, 3 not connectable, 4 scan
    /// response.
    pub le_event: Option<u8>,
    pub rssi: Option<i8>,
    /// Classic only: the class of device (major class in bits 8..12).
    pub class: Option<u32>,
    /// Classic only: page scan repetition mode and clock offset, for Create Connection.
    pub paging: Option<(u8, u16)>,
    /// Advertising data or extended inquiry response: see [`ad_structures`].
    pub data: &'a [u8],
}

impl Discovery<'_> {
    /// The device's name in its data (complete, else shortened), if any and valid UTF-8.
    pub fn name(&self) -> Option<&str> {
        let mut short = None;
        for (t, v) in ad_structures(self.data) {
            match t {
                AD_NAME_COMPLETE => return core::str::from_utf8(v).ok(),
                AD_NAME_SHORT => short = core::str::from_utf8(v).ok(),
                _ => {}
            }
        }
        short
    }

    /// LE appearance (what kind of device it says it is), if advertised.
    pub fn appearance(&self) -> Option<u16> {
        ad_structures(self.data)
            .find(|&(t, v)| t == AD_APPEARANCE && v.len() == 2)
            .map(|(_, v)| u16::from_le_bytes([v[0], v[1]]))
    }

    /// LE: the advertising flags (`FLAG_*`), if advertised.
    pub fn flags(&self) -> Option<u8> {
        ad_structures(self.data)
            .find(|&(t, v)| t == AD_FLAGS && !v.is_empty())
            .map(|(_, v)| v[0])
    }

    /// LE: the device does classic (BR/EDR) Bluetooth too: its flags do not say "BR/EDR not
    /// supported". Dual-mode earbuds advertise over LE (Fast Pair) but play audio on their
    /// classic side, at the same public address.
    pub fn classic_too(&self) -> bool {
        self.flags().is_some_and(|f| f & FLAG_NO_BREDR == 0)
    }

    /// LE: the device says it is an input device: the HID service in its service lists, or
    /// an appearance in the HID category.
    pub fn offers_hid(&self) -> bool {
        let hid_uuid = ad_structures(self.data).any(|(t, v)| {
            matches!(t, AD_UUID16_SOME | AD_UUID16_ALL)
                && v.as_chunks::<2>()
                    .0
                    .iter()
                    .any(|&u| u16::from_le_bytes(u) == crate::att::HID_SERVICE)
        });
        hid_uuid || self.appearance().is_some_and(|a| a >> 6 == 0x0f)
    }

    /// A short description of what the device is: from the LE appearance or the classic
    /// class of device.
    pub fn kind(&self) -> Option<&'static str> {
        if let Some(a) = self.appearance() {
            return appearance_name(a);
        }
        self.class.and_then(class_name)
    }
}

pub struct Discoveries<'a> {
    kind: Kind,
    p: &'a [u8],
    at: usize,
    left: u8,
}

impl<'a> Iterator for Discoveries<'a> {
    type Item = Discovery<'a>;

    fn next(&mut self) -> Option<Discovery<'a>> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let p = self.p;
        let at = self.at;
        let class = |at: usize| -> Option<u32> {
            let c = p.get(at..at + 3)?;
            Some(c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16)
        };
        let d = match self.kind {
            // event type, address type, address, data length, data, RSSI.
            Kind::Le => {
                let len = *p.get(at + 8)? as usize;
                let data = p.get(at + 9..at + 9 + len)?;
                let rssi = *p.get(at + 9 + len)? as i8;
                self.at = at + 10 + len;
                Discovery {
                    addr: BdAddr::from_wire(p.get(at + 2..)?)?,
                    addr_type: p[at + 1],
                    le_event: Some(p[at]),
                    rssi: (rssi != 127).then_some(rssi),
                    class: None,
                    paging: None,
                    data,
                }
            }
            // address, page scan repetition mode, 2 reserved, class, clock offset (14 bytes).
            Kind::Inquiry => {
                self.at = at + 14;
                Discovery {
                    addr: BdAddr::from_wire(p.get(at..at + 14)?)?,
                    addr_type: 0,
                    le_event: None,
                    rssi: None,
                    class: class(at + 9),
                    paging: crate::classic::inquiry_paging(p, at, false),
                    data: &[],
                }
            }
            // address, page scan repetition mode, reserved, class, clock offset, RSSI.
            Kind::InquiryRssi => {
                self.at = at + 14;
                Discovery {
                    addr: BdAddr::from_wire(p.get(at..at + 14)?)?,
                    addr_type: 0,
                    le_event: None,
                    rssi: Some(*p.get(at + 13)? as i8),
                    class: class(at + 8),
                    paging: crate::classic::inquiry_paging(p, at, true),
                    data: &[],
                }
            }
            // One response: as InquiryRssi, then 240 bytes of extended inquiry response.
            Kind::Extended => {
                self.left = 0;
                let eir = p.get(at + 14..)?;
                let end = eir.len().min(240);
                Discovery {
                    addr: BdAddr::from_wire(p.get(at..at + 14)?)?,
                    addr_type: 0,
                    le_event: None,
                    rssi: Some(*p.get(at + 13)? as i8),
                    class: class(at + 8),
                    paging: crate::classic::inquiry_paging(p, at, true),
                    data: &eir[..end],
                }
            }
        };
        Some(d)
    }
}

// AD / EIR structure types.
pub const AD_FLAGS: u8 = 0x01;
pub const AD_UUID16_SOME: u8 = 0x02;
pub const AD_UUID16_ALL: u8 = 0x03;
/// `AD_FLAGS` bit: the device does not do classic (BR/EDR) Bluetooth.
pub const FLAG_NO_BREDR: u8 = 0x04;
pub const AD_NAME_SHORT: u8 = 0x08;
pub const AD_NAME_COMPLETE: u8 = 0x09;
pub const AD_APPEARANCE: u8 = 0x19;
pub const AD_MANUFACTURER: u8 = 0xff;

/// The (type, value) structures of advertising data or an extended inquiry response. Stops at
/// a zero length (padding) or a structure running past the end.
pub fn ad_structures(d: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut at = 0;
    core::iter::from_fn(move || {
        let len = *d.get(at)? as usize;
        if len == 0 {
            return None;
        }
        let s = d.get(at + 1..at + 1 + len)?;
        at += 1 + len;
        Some((s[0], &s[1..]))
    })
}

/// Name of an LE appearance category (bits 6..15).
pub fn appearance_name(a: u16) -> Option<&'static str> {
    Some(match a {
        0x03c1 => "keyboard",
        0x03c2 => "mouse",
        0x03c3 => "joystick",
        0x03c4 => "gamepad",
        _ => match a >> 6 {
            1 => "phone",
            2 => "computer",
            3 => "watch",
            4 => "clock",
            5 => "display",
            6 => "remote control",
            8 => "tag",
            10 => "media player",
            13 => "thermometer",
            15 => "input device",
            0x21 => "speaker",
            0x25 => "headphones",
            _ => return None,
        },
    })
}

/// Name of a classic major device class (bits 8..12 of the class of device).
pub fn class_name(c: u32) -> Option<&'static str> {
    Some(match (c >> 8) & 0x1f {
        1 => "computer",
        2 => "phone",
        3 => "network access point",
        4 => "audio/video",
        5 => match (c >> 6) & 3 {
            1 => "keyboard",
            2 => "mouse",
            3 => "keyboard+mouse",
            _ => "input device",
        },
        6 => "imaging",
        7 => "wearable",
        8 => "toy",
        9 => "health",
        _ => return None,
    })
}
