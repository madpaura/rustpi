//! HID over GATT (HOGP) discovery as a GATT client: a state machine fed ATT responses, telling
//! what to send next, until it knows each HID service's report map and has subscribed to its
//! input reports. One request at a time (ATT allows no more).
//!
//! Order: primary services (HID ones kept), their characteristics, their descriptors (CCCDs,
//! report references), each report map (long read), each report's reference (report id and
//! type), then notifications on for every input report.

use alloc::vec::Vec;

use crate::att::{self, Pdu};
use crate::le16;

/// Largest report map kept (USB's limit too).
pub const MAX_REPORT_MAP: usize = 1024;

/// A HID service ready for use: its report map and the input reports that will notify.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HidService {
    pub report_map: Vec<u8>,
    /// (value handle, report id) of each subscribed input report.
    pub inputs: Vec<(u16, u8)>,
}

#[derive(Clone, Copy, Debug)]
struct Char {
    svc: usize,
    value: u16,
    props: u8,
    uuid: u16,
    cccd: Option<u16>,
    reference: Option<u16>,
    /// From the report reference: (id, type: 1 input, 2 output, 3 feature).
    report: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Services(u16),
    Characteristics(usize, u16),
    Descriptors(usize, u16),
    ReportMap(usize, u16),
    References(usize),
    Subscribe(usize),
    Done,
}

/// [`Next::Fail`] when the device has no HID service: not an input device (dual-mode audio
/// devices are paired on their classic side instead).
pub const NO_HID: &str = "no HID service (not a keyboard, mouse or other input device)";

/// What to do after a response.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Send(Pdu),
    Done(Vec<HidService>),
    /// The device wants an encrypted (paired) link first.
    NeedSecurity,
    Fail(&'static str),
}

pub struct Discovery {
    phase: Phase,
    services: Vec<(u16, u16)>,
    maps: Vec<Vec<u8>>,
    chars: Vec<Char>,
}

impl Discovery {
    /// A new discovery and its first request.
    pub fn start() -> (Self, Pdu) {
        let d = Discovery {
            phase: Phase::Services(1),
            services: Vec::new(),
            maps: Vec::new(),
            chars: Vec::new(),
        };
        (d, att::read_by_group_type(1, 0xffff, att::PRIMARY_SERVICE))
    }

    /// Feeds the response to the last request.
    pub fn on_response(&mut self, p: &[u8]) -> Next {
        if let Some((_, _, code)) = att::error(p) {
            if code == att::ERR_INSUFFICIENT_AUTHENTICATION
                || code == att::ERR_INSUFFICIENT_ENCRYPTION
            {
                return Next::NeedSecurity;
            }
            return self.on_error(code);
        }
        match self.phase {
            Phase::Services(_) if p.first() == Some(&att::READ_BY_GROUP_TYPE_RSP) => {
                let mut last = 0;
                for e in att::entries(p) {
                    let (Some(start), Some(end)) = (le16(e, 0), le16(e, 2)) else {
                        continue;
                    };
                    last = end;
                    if e.len() == 6 && le16(e, 4) == Some(att::HID_SERVICE) {
                        self.services.push((start, end));
                    }
                }
                if last == 0 || last == 0xffff {
                    return self.after_services();
                }
                self.phase = Phase::Services(last + 1);
                Next::Send(att::read_by_group_type(
                    last + 1,
                    0xffff,
                    att::PRIMARY_SERVICE,
                ))
            }
            Phase::Characteristics(s, _) if p.first() == Some(&att::READ_BY_TYPE_RSP) => {
                let mut last = 0;
                for e in att::entries(p) {
                    let (Some(decl), Some(&props), Some(value)) =
                        (le16(e, 0), e.get(2), le16(e, 3))
                    else {
                        continue;
                    };
                    last = decl;
                    let uuid = if e.len() == 7 {
                        le16(e, 5).unwrap_or(0)
                    } else {
                        0
                    };
                    self.chars.push(Char {
                        svc: s,
                        value,
                        props,
                        uuid,
                        cccd: None,
                        reference: None,
                        report: None,
                    });
                }
                self.next_in_service(s, last, true)
            }
            Phase::Descriptors(s, _) if p.first() == Some(&att::FIND_INFORMATION_RSP) => {
                let mut last = 0;
                for e in att::entries(p) {
                    let Some(h) = le16(e, 0) else { continue };
                    last = h;
                    let uuid = if e.len() == 4 {
                        le16(e, 2).unwrap_or(0)
                    } else {
                        0
                    };
                    if uuid != att::CCCD && uuid != att::REPORT_REFERENCE {
                        continue;
                    }
                    // The descriptor belongs to the characteristic declared last before it.
                    if let Some(c) = self
                        .chars
                        .iter_mut()
                        .filter(|c| c.svc == s && c.value < h)
                        .max_by_key(|c| c.value)
                    {
                        if uuid == att::CCCD {
                            c.cccd = Some(h);
                        } else {
                            c.reference = Some(h);
                        }
                    }
                }
                self.next_in_service(s, last, false)
            }
            Phase::ReportMap(s, offset)
                if matches!(p.first(), Some(&att::READ_RSP) | Some(&att::READ_BLOB_RSP)) =>
            {
                let data = &p[1..];
                let map = &mut self.maps[s];
                let room = MAX_REPORT_MAP.saturating_sub(map.len());
                map.extend_from_slice(&data[..data.len().min(room)]);
                // A full response means there may be more (Read Blob from the next offset).
                if data.len() == att::DEFAULT_MTU - 1 && map.len() < MAX_REPORT_MAP {
                    let off = offset + data.len() as u16;
                    self.phase = Phase::ReportMap(s, off);
                    let h = self.map_handle(s).unwrap_or(0);
                    return Next::Send(att::read_blob(h, off));
                }
                self.next_report_map(s + 1)
            }
            Phase::References(i) if p.first() == Some(&att::READ_RSP) => {
                if let (Some(&id), Some(&kind)) = (p.get(1), p.get(2)) {
                    self.chars[i].report = Some((id, kind));
                }
                self.next_reference(i + 1)
            }
            Phase::Subscribe(i) if p.first() == Some(&att::WRITE_RSP) => self.next_subscribe(i + 1),
            _ => Next::Fail("unexpected response"),
        }
    }

    fn on_error(&mut self, code: u8) -> Next {
        match self.phase {
            // "Not found" ends a discovery range.
            Phase::Services(_) if code == att::ERR_ATTRIBUTE_NOT_FOUND => self.after_services(),
            Phase::Characteristics(s, _) if code == att::ERR_ATTRIBUTE_NOT_FOUND => {
                self.next_in_service(s, 0xffff, true)
            }
            Phase::Descriptors(s, _) if code == att::ERR_ATTRIBUTE_NOT_FOUND => {
                self.next_in_service(s, 0xffff, false)
            }
            // A map shorter than expected ("attribute not long", or anything else): keep what came.
            Phase::ReportMap(s, off) if off > 0 => self.next_report_map(s + 1),
            // A report whose reference cannot be read is left out; one that will not subscribe
            // too.
            Phase::References(i) => self.next_reference(i + 1),
            Phase::Subscribe(i) => {
                self.chars[i].cccd = None;
                self.next_subscribe(i + 1)
            }
            _ => Next::Fail("the device refused a discovery request"),
        }
    }

    fn after_services(&mut self) -> Next {
        if self.services.is_empty() {
            self.phase = Phase::Done;
            return Next::Fail(NO_HID);
        }
        self.maps = self.services.iter().map(|_| Vec::new()).collect();
        let (start, end) = self.services[0];
        self.phase = Phase::Characteristics(0, start);
        Next::Send(att::read_by_type(start, end, att::CHARACTERISTIC))
    }

    /// Continues a characteristic or descriptor walk of service `s` after handle `last`.
    fn next_in_service(&mut self, s: usize, last: u16, chars: bool) -> Next {
        let (_, end) = self.services[s];
        if last != 0 && last < end {
            let from = last + 1;
            return if chars {
                self.phase = Phase::Characteristics(s, from);
                Next::Send(att::read_by_type(from, end, att::CHARACTERISTIC))
            } else {
                self.phase = Phase::Descriptors(s, from);
                Next::Send(att::find_information(from, end))
            };
        }
        if s + 1 < self.services.len() {
            let (start, end) = self.services[s + 1];
            return if chars {
                self.phase = Phase::Characteristics(s + 1, start);
                Next::Send(att::read_by_type(start, end, att::CHARACTERISTIC))
            } else {
                self.phase = Phase::Descriptors(s + 1, start);
                Next::Send(att::find_information(start, end))
            };
        }
        if chars {
            let (start, end) = self.services[0];
            self.phase = Phase::Descriptors(0, start);
            Next::Send(att::find_information(start, end))
        } else {
            self.next_report_map(0)
        }
    }

    fn map_handle(&self, s: usize) -> Option<u16> {
        self.chars
            .iter()
            .find(|c| c.svc == s && c.uuid == att::HID_REPORT_MAP)
            .map(|c| c.value)
    }

    fn next_report_map(&mut self, from: usize) -> Next {
        for s in from..self.services.len() {
            if let Some(h) = self.map_handle(s) {
                self.phase = Phase::ReportMap(s, 0);
                return Next::Send(att::read(h));
            }
        }
        self.next_reference(0)
    }

    fn next_reference(&mut self, from: usize) -> Next {
        for i in from..self.chars.len() {
            let c = &self.chars[i];
            if c.uuid == att::HID_REPORT
                && let Some(r) = c.reference
            {
                self.phase = Phase::References(i);
                return Next::Send(att::read(r));
            }
        }
        self.next_subscribe(0)
    }

    /// Whether characteristic `c` is an input report to subscribe to.
    fn is_input(c: &Char) -> bool {
        c.uuid == att::HID_REPORT
            && c.props & att::PROP_NOTIFY != 0
            && c.cccd.is_some()
            && c.report.is_none_or(|(_, kind)| kind == 1)
    }

    fn next_subscribe(&mut self, from: usize) -> Next {
        for i in from..self.chars.len() {
            if Self::is_input(&self.chars[i]) {
                self.phase = Phase::Subscribe(i);
                return Next::Send(att::write(self.chars[i].cccd.unwrap_or(0), &[1, 0]));
            }
        }
        self.phase = Phase::Done;
        let mut out = Vec::new();
        for (s, map) in self.maps.iter_mut().enumerate() {
            let inputs: Vec<(u16, u8)> = self
                .chars
                .iter()
                .filter(|c| c.svc == s && Self::is_input(c))
                .map(|c| (c.value, c.report.map_or(0, |(id, _)| id)))
                .collect();
            if !map.is_empty() && !inputs.is_empty() {
                out.push(HidService {
                    report_map: core::mem::take(map),
                    inputs,
                });
            }
        }
        if out.is_empty() {
            return Next::Fail("the HID service has no usable input reports");
        }
        Next::Done(out)
    }
}
