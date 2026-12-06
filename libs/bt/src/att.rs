//! ATT, the attribute protocol (Core Vol 3 Part F): the requests a GATT client sends, the
//! responses it reads, and the answers it owes a peer that asks it something.

use crate::le16;

pub const ERROR_RSP: u8 = 0x01;
pub const EXCHANGE_MTU_REQ: u8 = 0x02;
pub const EXCHANGE_MTU_RSP: u8 = 0x03;
pub const FIND_INFORMATION_REQ: u8 = 0x04;
pub const FIND_INFORMATION_RSP: u8 = 0x05;
pub const FIND_BY_TYPE_VALUE_REQ: u8 = 0x06;
pub const READ_BY_TYPE_REQ: u8 = 0x08;
pub const READ_BY_TYPE_RSP: u8 = 0x09;
pub const READ_REQ: u8 = 0x0a;
pub const READ_RSP: u8 = 0x0b;
pub const READ_BLOB_REQ: u8 = 0x0c;
pub const READ_BLOB_RSP: u8 = 0x0d;
pub const READ_BY_GROUP_TYPE_REQ: u8 = 0x10;
pub const READ_BY_GROUP_TYPE_RSP: u8 = 0x11;
pub const WRITE_REQ: u8 = 0x12;
pub const WRITE_RSP: u8 = 0x13;
pub const HANDLE_VALUE_NTF: u8 = 0x1b;
pub const HANDLE_VALUE_IND: u8 = 0x1d;
pub const HANDLE_VALUE_CFM: u8 = 0x1e;
pub const WRITE_CMD: u8 = 0x52;

// Error codes.
pub const ERR_INVALID_HANDLE: u8 = 0x01;
pub const ERR_INSUFFICIENT_AUTHENTICATION: u8 = 0x05;
pub const ERR_REQUEST_NOT_SUPPORTED: u8 = 0x06;
pub const ERR_ATTRIBUTE_NOT_FOUND: u8 = 0x0a;
pub const ERR_INSUFFICIENT_ENCRYPTION: u8 = 0x0f;

/// The MTU every LE link starts with (and the one this client keeps: every PDU then fits one
/// controller buffer).
pub const DEFAULT_MTU: usize = 23;

// GATT UUIDs (16-bit).
pub const PRIMARY_SERVICE: u16 = 0x2800;
pub const CHARACTERISTIC: u16 = 0x2803;
pub const CCCD: u16 = 0x2902;
pub const REPORT_REFERENCE: u16 = 0x2908;
pub const HID_SERVICE: u16 = 0x1812;
pub const HID_REPORT_MAP: u16 = 0x2a4b;
pub const HID_REPORT: u16 = 0x2a4d;
pub const HID_PROTOCOL_MODE: u16 = 0x2a4e;
pub const BOOT_KEYBOARD_INPUT: u16 = 0x2a22;
pub const BOOT_MOUSE_INPUT: u16 = 0x2a33;

/// Characteristic property bits.
pub const PROP_READ: u8 = 0x02;
pub const PROP_NOTIFY: u8 = 0x10;
pub const PROP_INDICATE: u8 = 0x20;

/// A request's bytes (fixed size: at most the default MTU).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pdu {
    pub buf: [u8; DEFAULT_MTU],
    pub len: usize,
}

impl Pdu {
    fn new(parts: &[&[u8]]) -> Self {
        let mut p = Pdu {
            buf: [0; DEFAULT_MTU],
            len: 0,
        };
        for part in parts {
            let n = part.len().min(DEFAULT_MTU - p.len);
            p.buf[p.len..p.len + n].copy_from_slice(&part[..n]);
            p.len += n;
        }
        p
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn range(op: u8, start: u16, end: u16, uuid: u16) -> Pdu {
    Pdu::new(&[
        &[op],
        &start.to_le_bytes(),
        &end.to_le_bytes(),
        &uuid.to_le_bytes(),
    ])
}

pub fn read_by_group_type(start: u16, end: u16, uuid: u16) -> Pdu {
    range(READ_BY_GROUP_TYPE_REQ, start, end, uuid)
}

pub fn read_by_type(start: u16, end: u16, uuid: u16) -> Pdu {
    range(READ_BY_TYPE_REQ, start, end, uuid)
}

pub fn find_information(start: u16, end: u16) -> Pdu {
    Pdu::new(&[
        &[FIND_INFORMATION_REQ],
        &start.to_le_bytes(),
        &end.to_le_bytes(),
    ])
}

pub fn read(handle: u16) -> Pdu {
    Pdu::new(&[&[READ_REQ], &handle.to_le_bytes()])
}

pub fn read_blob(handle: u16, offset: u16) -> Pdu {
    Pdu::new(&[
        &[READ_BLOB_REQ],
        &handle.to_le_bytes(),
        &offset.to_le_bytes(),
    ])
}

pub fn write(handle: u16, value: &[u8]) -> Pdu {
    Pdu::new(&[&[WRITE_REQ], &handle.to_le_bytes(), value])
}

/// An Error Response: (request opcode, handle, error code).
pub fn error(p: &[u8]) -> Option<(u8, u16, u8)> {
    (*p.first()? == ERROR_RSP).then_some((*p.get(1)?, le16(p, 2)?, *p.get(4)?))
}

pub fn error_rsp(req: u8, handle: u16, code: u8) -> Pdu {
    Pdu::new(&[&[ERROR_RSP, req], &handle.to_le_bytes(), &[code]])
}

/// The answer this client gives a request from its peer (it serves no attributes): the MTU
/// it keeps, "not found" for discovery, "not supported" otherwise. `None` for commands and
/// notifications (no answer), and for confirmations of nothing.
pub fn answer_request(p: &[u8]) -> Option<Pdu> {
    let op = *p.first()?;
    let handle = le16(p, 1).unwrap_or(0);
    match op {
        EXCHANGE_MTU_REQ => Some(Pdu::new(&[
            &[EXCHANGE_MTU_RSP],
            &(DEFAULT_MTU as u16).to_le_bytes(),
        ])),
        FIND_INFORMATION_REQ
        | FIND_BY_TYPE_VALUE_REQ
        | READ_BY_TYPE_REQ
        | READ_BY_GROUP_TYPE_REQ => Some(error_rsp(op, handle, ERR_ATTRIBUTE_NOT_FOUND)),
        HANDLE_VALUE_IND => Some(Pdu::new(&[&[HANDLE_VALUE_CFM]])),
        // Commands (bit 6) and responses/notifications need no answer.
        _ if op & 0x40 != 0 => None,
        READ_REQ | READ_BLOB_REQ | WRITE_REQ | 0x0e | 0x16 | 0x18 | 0x20 => {
            Some(error_rsp(op, handle, ERR_INVALID_HANDLE))
        }
        _ => None,
    }
}

/// Whether `op` is a request from a peer (needs [`answer_request`]).
pub fn is_peer_request(op: u8) -> bool {
    matches!(
        op,
        EXCHANGE_MTU_REQ
            | FIND_INFORMATION_REQ
            | FIND_BY_TYPE_VALUE_REQ
            | READ_BY_TYPE_REQ
            | READ_REQ
            | READ_BLOB_REQ
            | 0x0e
            | READ_BY_GROUP_TYPE_REQ
            | WRITE_REQ
            | 0x16
            | 0x18
            | 0x20
            | HANDLE_VALUE_IND
    )
}

/// The (handle, value) of a notification or indication.
pub fn notification(p: &[u8]) -> Option<(u16, &[u8])> {
    match *p.first()? {
        HANDLE_VALUE_NTF | HANDLE_VALUE_IND => Some((le16(p, 1)?, p.get(3..)?)),
        _ => None,
    }
}

/// The entries of a response whose entries have a fixed length given in its second byte
/// (Read By Type, Read By Group Type) or format (Find Information: 1 = 16-bit UUIDs, entries
/// of 4 bytes; 2 = 128-bit, 18 bytes).
pub fn entries(p: &[u8]) -> impl Iterator<Item = &[u8]> {
    let len = match (p.first(), p.get(1)) {
        (Some(&FIND_INFORMATION_RSP), Some(1)) => 4,
        (Some(&FIND_INFORMATION_RSP), Some(2)) => 18,
        (Some(&FIND_INFORMATION_RSP), _) => 0,
        (Some(_), Some(&l)) => l as usize,
        _ => 0,
    };
    let body = p.get(2..).unwrap_or(&[]);
    let chunks = if len == 0 { &[][..] } else { body };
    chunks
        .chunks_exact(len.max(1))
        .take(if len == 0 { 0 } else { usize::MAX })
}
