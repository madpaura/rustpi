//! SDP, the Service Discovery Protocol (Bluetooth Core, Vol 3, Part B): data elements (read and
//! written), our server's records and answers, and the client's search for a peer's services.
//!
//! Everything in SDP is big-endian. Parsing is total and bounded: nesting is limited
//! ([`MAX_DEPTH`]) and malformed input gives `None`. Allocates.

use alloc::vec::Vec;

/// UUIDs as 128-bit values; 16- and 32-bit ones are aliases in the Bluetooth base UUID
/// (`0000xxxx-0000-1000-8000-00805F9B34FB`).
pub const BASE_UUID: u128 = 0x0000_0000_0000_1000_8000_0080_5f9b_34fb;

pub const fn uuid16(u: u16) -> u128 {
    BASE_UUID | (u as u128) << 96
}

// Protocols.
pub const UUID_L2CAP: u16 = 0x0100;
pub const UUID_RFCOMM: u16 = 0x0003;
pub const UUID_AVDTP: u16 = 0x0019;
pub const UUID_AVCTP: u16 = 0x0017;
// Service classes and profiles.
pub const UUID_PUBLIC_BROWSE: u16 = 0x1002;
pub const UUID_AUDIO_SOURCE: u16 = 0x110a;
pub const UUID_AUDIO_SINK: u16 = 0x110b;
pub const UUID_A2DP: u16 = 0x110d;
pub const UUID_HEADSET: u16 = 0x1108;
pub const UUID_HEADSET_AG: u16 = 0x1112;
pub const UUID_HANDSFREE: u16 = 0x111e;
pub const UUID_HANDSFREE_AG: u16 = 0x111f;
pub const UUID_GENERIC_AUDIO: u16 = 0x1203;

// Attribute ids.
pub const ATTR_RECORD_HANDLE: u16 = 0x0000;
pub const ATTR_SERVICE_CLASS_IDS: u16 = 0x0001;
pub const ATTR_PROTOCOLS: u16 = 0x0004;
pub const ATTR_BROWSE_GROUPS: u16 = 0x0005;
pub const ATTR_PROFILES: u16 = 0x0009;
pub const ATTR_SERVICE_NAME: u16 = 0x0100;
pub const ATTR_NETWORK: u16 = 0x0301;
pub const ATTR_SUPPORTED_FEATURES: u16 = 0x0311;

// PDU ids.
pub const ERROR_RESPONSE: u8 = 0x01;
pub const SERVICE_SEARCH_REQUEST: u8 = 0x02;
pub const SERVICE_SEARCH_RESPONSE: u8 = 0x03;
pub const SERVICE_ATTRIBUTE_REQUEST: u8 = 0x04;
pub const SERVICE_ATTRIBUTE_RESPONSE: u8 = 0x05;
pub const SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
pub const SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;

// Error codes.
const ERR_INVALID_HANDLE: u16 = 0x0002;
const ERR_INVALID_SYNTAX: u16 = 0x0003;
const ERR_INVALID_CONTINUATION: u16 = 0x0005;

/// Deepest nesting of sequences parsed.
pub const MAX_DEPTH: usize = 8;

/// One data element. Sequences and alternatives keep their bytes: iterate them with
/// [`items`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elem<'a> {
    Nil,
    Uint(u64),
    Int(i64),
    Uuid(u128),
    Text(&'a [u8]),
    Bool(bool),
    Seq(&'a [u8]),
    Alt(&'a [u8]),
    Url(&'a [u8]),
}

impl<'a> Elem<'a> {
    pub fn uint(&self) -> Option<u64> {
        match *self {
            Elem::Uint(v) => Some(v),
            _ => None,
        }
    }

    pub fn uuid(&self) -> Option<u128> {
        match *self {
            Elem::Uuid(u) => Some(u),
            _ => None,
        }
    }

    /// The members of a sequence or alternative (nothing for other elements).
    pub fn items(&self) -> Items<'a> {
        match *self {
            Elem::Seq(b) | Elem::Alt(b) => items(b),
            _ => items(&[]),
        }
    }
}

/// Reads one element at the start of `b`: the element and the bytes it took.
pub fn parse(b: &[u8]) -> Option<(Elem<'_>, usize)> {
    let h = *b.first()?;
    let (t, si) = (h >> 3, h & 7);
    let (len, at): (usize, usize) = match si {
        0..=4 if t == 0 => (0, 1),
        0..=4 => (1usize << si, 1),
        5 => (*b.get(1)? as usize, 2),
        6 => (u16::from_be_bytes([*b.get(1)?, *b.get(2)?]) as usize, 3),
        _ => (
            u32::from_be_bytes(b.get(1..5)?.try_into().ok()?) as usize,
            5,
        ),
    };
    let v = b.get(at..at.checked_add(len)?)?;
    let be = |v: &[u8]| v.iter().fold(0u128, |a, &x| a << 8 | x as u128);
    let e = match t {
        0 => Elem::Nil,
        1 if len <= 8 => Elem::Uint(be(v) as u64),
        1 => Elem::Uint(be(&v[len - 8..]) as u64),
        2 if len <= 8 => {
            let shift = 64 - 8 * len as u32;
            Elem::Int(((be(v) as u64) << shift) as i64 >> shift)
        }
        3 => match len {
            2 | 4 => Elem::Uuid(BASE_UUID | be(v) << 96),
            16 => Elem::Uuid(be(v)),
            _ => return None,
        },
        4 => Elem::Text(v),
        5 if len == 1 => Elem::Bool(v[0] != 0),
        6 => Elem::Seq(v),
        7 => Elem::Alt(v),
        8 => Elem::Url(v),
        _ => return None,
    };
    Some((e, at + len))
}

/// The elements one after another in `b` (a sequence's contents). Stops at the first malformed
/// one.
pub fn items(b: &[u8]) -> Items<'_> {
    Items { b }
}

pub struct Items<'a> {
    b: &'a [u8],
}

impl<'a> Iterator for Items<'a> {
    type Item = Elem<'a>;

    fn next(&mut self) -> Option<Elem<'a>> {
        let (e, n) = parse(self.b)?;
        self.b = &self.b[n..];
        Some(e)
    }
}

/// Whether `uuid` appears anywhere in the element (sequences searched to [`MAX_DEPTH`]).
pub fn contains_uuid(e: &Elem<'_>, uuid: u128) -> bool {
    fn walk(e: &Elem<'_>, uuid: u128, depth: usize) -> bool {
        match e {
            Elem::Uuid(u) => *u == uuid,
            Elem::Seq(_) | Elem::Alt(_) if depth < MAX_DEPTH => {
                e.items().any(|x| walk(&x, uuid, depth + 1))
            }
            _ => false,
        }
    }
    walk(e, uuid, 0)
}

// ---- writing --------------------------------------------------------------------------------

/// Builds data elements.
#[derive(Default)]
pub struct W(pub Vec<u8>);

impl W {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.extend_from_slice(&[0x08, v]);
        self
    }

    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.0.push(0x09);
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.push(0x0a);
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn uuid16(&mut self, v: u16) -> &mut Self {
        self.0.push(0x19);
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn text(&mut self, s: &str) -> &mut Self {
        let b = &s.as_bytes()[..s.len().min(255)];
        self.0.extend_from_slice(&[0x25, b.len() as u8]);
        self.0.extend_from_slice(b);
        self
    }

    /// A sequence of what `f` writes.
    pub fn seq(&mut self, f: impl FnOnce(&mut W)) -> &mut Self {
        let mut inner = W::new();
        f(&mut inner);
        let n = inner.0.len();
        if n < 256 {
            self.0.extend_from_slice(&[0x35, n as u8]);
        } else {
            self.0.push(0x36);
            self.0.extend_from_slice(&(n.min(0xffff) as u16).to_be_bytes());
        }
        self.0.extend_from_slice(&inner.0);
        self
    }
}

// ---- PDUs -----------------------------------------------------------------------------------

/// A PDU: id, transaction id, parameter length, parameters.
pub fn pdu(id: u8, tid: u16, params: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + params.len());
    v.push(id);
    v.extend_from_slice(&tid.to_be_bytes());
    v.extend_from_slice(&(params.len() as u16).to_be_bytes());
    v.extend_from_slice(params);
    v
}

/// A PDU's (id, transaction id, parameters); `None` if the length does not match.
pub fn parse_pdu(p: &[u8]) -> Option<(u8, u16, &[u8])> {
    let len = u16::from_be_bytes([*p.get(3)?, *p.get(4)?]) as usize;
    let params = p.get(5..)?;
    (params.len() == len).then_some((p[0], u16::from_be_bytes([p[1], p[2]]), params))
}

fn error(tid: u16, code: u16) -> Vec<u8> {
    pdu(ERROR_RESPONSE, tid, &code.to_be_bytes())
}

/// A Service Search Attribute Request: the services that have `uuid`, all their attributes,
/// at most `max` bytes per answer, continuing from `cont` (empty: from the start).
pub fn search_attribute_request(tid: u16, uuid: u16, max: u16, cont: &[u8]) -> Vec<u8> {
    let mut w = W::new();
    w.seq(|w| {
        w.uuid16(uuid);
    });
    w.0.extend_from_slice(&max.to_be_bytes());
    w.seq(|w| {
        w.u32(0x0000_ffff);
    });
    w.0.push(cont.len().min(16) as u8);
    w.0.extend_from_slice(&cont[..cont.len().min(16)]);
    pdu(SEARCH_ATTRIBUTE_REQUEST, tid, &w.0)
}

/// A Service Search Attribute Response: (this part of the attribute lists, the continuation
/// state: empty when it is the last part).
pub fn search_attribute_response(params: &[u8]) -> Option<(&[u8], &[u8])> {
    let n = u16::from_be_bytes([*params.first()?, *params.get(1)?]) as usize;
    let lists = params.get(2..2 + n)?;
    let clen = *params.get(2 + n)? as usize;
    let cont = params.get(3 + n..3 + n + clen)?;
    (clen <= 16 && params.len() == 3 + n + clen).then_some((lists, cont))
}

/// What a peer's record says about one of its services.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Service {
    /// The service class (the first of the record's class list).
    pub class: u128,
    /// L2CAP PSM to connect to, and the RFCOMM server channel (when over RFCOMM).
    pub psm: Option<u16>,
    pub rfcomm: Option<u8>,
    /// The profile's version (major.minor as 0xMMmm), from the profile descriptor list.
    pub version: Option<u16>,
    /// SupportedFeatures (0x0311).
    pub features: Option<u16>,
}

/// The services in complete attribute lists (a sequence of records, each a sequence of
/// attribute id / value pairs).
pub fn services(lists: &[u8]) -> Vec<Service> {
    let mut out = Vec::new();
    let Some((Elem::Seq(records), _)) = parse(lists) else {
        return out;
    };
    for rec in items(records) {
        let Elem::Seq(attrs) = rec else { continue };
        let mut s = Service::default();
        let mut it = items(attrs);
        while let (Some(id), Some(v)) = (it.next(), it.next()) {
            let Some(id) = id.uint() else { break };
            match id as u16 {
                ATTR_SERVICE_CLASS_IDS => {
                    s.class = v.items().next().and_then(|e| e.uuid()).unwrap_or(0);
                }
                ATTR_PROTOCOLS => {
                    for p in v.items() {
                        let mut f = p.items();
                        match (f.next().and_then(|e| e.uuid()), f.next()) {
                            (Some(u), Some(Elem::Uint(psm))) if u == uuid16(UUID_L2CAP) => {
                                s.psm = Some(psm as u16)
                            }
                            (Some(u), Some(Elem::Uint(ch))) if u == uuid16(UUID_RFCOMM) => {
                                s.rfcomm = Some(ch as u8)
                            }
                            _ => {}
                        }
                    }
                }
                ATTR_PROFILES => {
                    s.version = v
                        .items()
                        .next()
                        .and_then(|p| p.items().nth(1))
                        .and_then(|e| e.uint())
                        .map(|v| v as u16);
                }
                ATTR_SUPPORTED_FEATURES => s.features = v.uint().map(|v| v as u16),
                _ => {}
            }
        }
        out.push(s);
    }
    out
}

// ---- our server -----------------------------------------------------------------------------

/// A record: (attribute id, encoded value) in increasing id order.
pub struct Record {
    pub handle: u32,
    pub attrs: Vec<(u16, Vec<u8>)>,
}

impl Record {
    fn new(handle: u32) -> Self {
        let mut w = W::new();
        w.u32(handle);
        Self {
            handle,
            attrs: alloc::vec![(ATTR_RECORD_HANDLE, w.0)],
        }
    }

    fn attr(mut self, id: u16, f: impl FnOnce(&mut W)) -> Self {
        let mut w = W::new();
        f(&mut w);
        self.attrs.push((id, w.0));
        self
    }

    fn has_uuid(&self, uuid: u128) -> bool {
        self.attrs.iter().any(|(_, v)| {
            parse(v).is_some_and(|(e, _)| contains_uuid(&e, uuid))
        })
    }

    /// The record's attributes whose ids are in `ranges`, as one sequence.
    fn encode(&self, ranges: &[(u16, u16)]) -> Vec<u8> {
        let mut w = W::new();
        w.seq(|w| {
            for (id, v) in &self.attrs {
                if ranges.iter().any(|(a, b)| (*a..=*b).contains(id)) {
                    w.u16(*id);
                    w.0.extend_from_slice(v);
                }
            }
        });
        w.0
    }
}

/// Our A2DP source record (AVDTP 1.3, A2DP 1.3, a player).
pub fn a2dp_source_record(handle: u32) -> Record {
    Record::new(handle)
        .attr(ATTR_SERVICE_CLASS_IDS, |w| {
            w.seq(|w| {
                w.uuid16(UUID_AUDIO_SOURCE);
            });
        })
        .attr(ATTR_PROTOCOLS, |w| {
            w.seq(|w| {
                w.seq(|w| {
                    w.uuid16(UUID_L2CAP).u16(crate::chan::PSM_AVDTP);
                })
                .seq(|w| {
                    w.uuid16(UUID_AVDTP).u16(0x0103);
                });
            });
        })
        .attr(ATTR_BROWSE_GROUPS, |w| {
            w.seq(|w| {
                w.uuid16(UUID_PUBLIC_BROWSE);
            });
        })
        .attr(ATTR_PROFILES, |w| {
            w.seq(|w| {
                w.seq(|w| {
                    w.uuid16(UUID_A2DP).u16(0x0103);
                });
            });
        })
        .attr(ATTR_SERVICE_NAME, |w| {
            w.text("Audio Source");
        })
        .attr(ATTR_SUPPORTED_FEATURES, |w| {
            w.u16(0x0001);
        })
}

/// Our hands-free audio gateway record (HFP 1.7) on RFCOMM channel `channel`, with the
/// gateway's SDP feature bits `features`.
pub fn hfp_ag_record(handle: u32, channel: u8, features: u16) -> Record {
    Record::new(handle)
        .attr(ATTR_SERVICE_CLASS_IDS, |w| {
            w.seq(|w| {
                w.uuid16(UUID_HANDSFREE_AG).uuid16(UUID_GENERIC_AUDIO);
            });
        })
        .attr(ATTR_PROTOCOLS, |w| {
            w.seq(|w| {
                w.seq(|w| {
                    w.uuid16(UUID_L2CAP);
                })
                .seq(|w| {
                    w.uuid16(UUID_RFCOMM).u8(channel);
                });
            });
        })
        .attr(ATTR_BROWSE_GROUPS, |w| {
            w.seq(|w| {
                w.uuid16(UUID_PUBLIC_BROWSE);
            });
        })
        .attr(ATTR_PROFILES, |w| {
            w.seq(|w| {
                w.seq(|w| {
                    w.uuid16(UUID_HANDSFREE).u16(0x0107);
                });
            });
        })
        .attr(ATTR_SERVICE_NAME, |w| {
            w.text("Hands-Free Audio Gateway");
        })
        // No voice-call network: we are not a phone.
        .attr(ATTR_NETWORK, |w| {
            w.u8(0);
        })
        .attr(ATTR_SUPPORTED_FEATURES, |w| {
            w.u16(features);
        })
}

/// Our SDP server: answers a peer's requests from our records.
pub struct Server {
    pub records: Vec<Record>,
}

impl Server {
    /// The answer to request PDU `req` (`mtu`: the most the answer may take on the channel).
    pub fn respond(&self, req: &[u8], mtu: u16) -> Vec<u8> {
        let Some((id, tid, p)) = parse_pdu(req) else {
            return error(0, ERR_INVALID_SYNTAX);
        };
        match id {
            SERVICE_SEARCH_REQUEST => self.search(tid, p),
            SERVICE_ATTRIBUTE_REQUEST => self.attributes(tid, p, mtu),
            SEARCH_ATTRIBUTE_REQUEST => self.search_attributes(tid, p, mtu),
            _ => error(tid, ERR_INVALID_SYNTAX),
        }
    }

    /// The records matching a search pattern (every UUID of it present).
    fn matching(&self, pattern: &Elem<'_>) -> Option<Vec<&Record>> {
        let uuids: Vec<u128> = pattern.items().filter_map(|e| e.uuid()).collect();
        if uuids.is_empty() || uuids.len() > 12 {
            return None;
        }
        Some(
            self.records
                .iter()
                .filter(|r| uuids.iter().all(|u| r.has_uuid(*u)))
                .collect(),
        )
    }

    fn search(&self, tid: u16, p: &[u8]) -> Vec<u8> {
        let Some((pattern @ Elem::Seq(_), n)) = parse(p) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let Some(recs) = self.matching(&pattern) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let max = p
            .get(n..n + 2)
            .map_or(0, |b| u16::from_be_bytes([b[0], b[1]])) as usize;
        let hs: Vec<u32> = recs.iter().map(|r| r.handle).take(max).collect();
        let mut out = Vec::new();
        out.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        out.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        for h in hs {
            out.extend_from_slice(&h.to_be_bytes());
        }
        out.push(0);
        pdu(SERVICE_SEARCH_RESPONSE, tid, &out)
    }

    fn attributes(&self, tid: u16, p: &[u8], mtu: u16) -> Vec<u8> {
        let Some(h) = p.get(..4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let Some(rec) = self.records.iter().find(|r| r.handle == h) else {
            return error(tid, ERR_INVALID_HANDLE);
        };
        let rest = &p[4..];
        let Some(max) = rest.get(..2).map(|b| u16::from_be_bytes([b[0], b[1]])) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let Some((ranges, n)) = id_ranges(&rest[2..]) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let whole = rec.encode(&ranges);
        continued(SERVICE_ATTRIBUTE_RESPONSE, tid, &whole, &rest[2 + n..], max, mtu)
    }

    fn search_attributes(&self, tid: u16, p: &[u8], mtu: u16) -> Vec<u8> {
        let Some((pattern @ Elem::Seq(_), n)) = parse(p) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let Some(recs) = self.matching(&pattern) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let rest = &p[n..];
        let Some(max) = rest.get(..2).map(|b| u16::from_be_bytes([b[0], b[1]])) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let Some((ranges, m)) = id_ranges(&rest[2..]) else {
            return error(tid, ERR_INVALID_SYNTAX);
        };
        let mut w = W::new();
        w.seq(|w| {
            for r in &recs {
                w.0.extend_from_slice(&r.encode(&ranges));
            }
        });
        continued(SEARCH_ATTRIBUTE_RESPONSE, tid, &w.0, &rest[2 + m..], max, mtu)
    }
}

/// An attribute id list: 16-bit ids and 32-bit ranges, as inclusive ranges; and its length.
fn id_ranges(b: &[u8]) -> Option<(Vec<(u16, u16)>, usize)> {
    let (Elem::Seq(s), n) = parse(b)? else {
        return None;
    };
    let mut v = Vec::new();
    let mut at = 0;
    while at < s.len() {
        let (e, k) = parse(&s[at..])?;
        match (s[at] & 7, e) {
            (1, Elem::Uint(id)) => v.push((id as u16, id as u16)),
            (2, Elem::Uint(r)) => v.push(((r >> 16) as u16, r as u16)),
            _ => return None,
        }
        at += k;
        if v.len() > 64 {
            return None;
        }
    }
    Some((v, n))
}

/// The part of `whole` this answer carries: from the offset in the request's continuation
/// state (2 bytes, ours), at most `max` bytes and what fits the channel; with the continuation
/// state for the next part.
fn continued(id: u8, tid: u16, whole: &[u8], cont: &[u8], max: u16, mtu: u16) -> Vec<u8> {
    let from = match cont {
        [0] => 0,
        [2, a, b] => u16::from_be_bytes([*a, *b]) as usize,
        _ => return error(tid, ERR_INVALID_CONTINUATION),
    };
    if from > whole.len() {
        return error(tid, ERR_INVALID_CONTINUATION);
    }
    // PDU header 5, byte count 2, continuation up to 3.
    let room = (max as usize).min((mtu as usize).saturating_sub(10)).max(1);
    let to = whole.len().min(from + room);
    let mut out = Vec::with_capacity(5 + to - from);
    out.extend_from_slice(&((to - from) as u16).to_be_bytes());
    out.extend_from_slice(&whole[from..to]);
    if to < whole.len() {
        out.push(2);
        out.extend_from_slice(&(to as u16).to_be_bytes());
    } else {
        out.push(0);
    }
    pdu(id, tid, &out)
}
