//! H4: HCI packets on a UART, each preceded by its type byte (Bluetooth Core, Vol 4, Part A).

/// Packet type bytes.
pub const COMMAND: u8 = 0x01;
pub const ACL: u8 = 0x02;
pub const SCO: u8 = 0x03;
pub const EVENT: u8 = 0x04;

/// Largest packet the deframer keeps (type byte excluded): an event is at most 2 + 255 bytes,
/// ACL data as large as the controller's buffers (the BCM43430's are 1021 bytes).
pub const MAX_PACKET: usize = 4 + 1021;

/// A complete packet: its type and its bytes (header included, type byte excluded).
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub kind: u8,
    pub data: &'a [u8],
}

/// What [`Deframer::push`] made of a byte.
#[derive(Debug, PartialEq, Eq)]
pub enum Push<'a> {
    /// Part of a packet still arriving.
    More,
    /// The last byte of a packet.
    Packet(Packet<'a>),
    /// A byte that cannot start a packet, or a packet too large to keep (skipped whole):
    /// counted, resynchronised on the next type byte.
    Dropped,
}

/// Reassembles packets from the byte stream, one byte at a time (interrupt context friendly:
/// fixed buffer, no allocation).
pub struct Deframer {
    buf: [u8; MAX_PACKET],
    kind: u8,
    len: usize,
    /// Bytes of the packet still to come once its header is known (`None`: header incomplete).
    need: Option<usize>,
    /// Bytes of an oversize packet still to skip.
    skip: usize,
    pub dropped: u64,
}

impl Default for Deframer {
    fn default() -> Self {
        Self::new()
    }
}

/// Header length and the total length the header announces, per packet type.
fn header(kind: u8, h: &[u8]) -> Option<(usize, Option<usize>)> {
    match kind {
        EVENT => Some((2, (h.len() >= 2).then(|| 2 + h[1] as usize))),
        ACL => Some((
            4,
            (h.len() >= 4).then(|| 4 + u16::from_le_bytes([h[2], h[3]]) as usize),
        )),
        SCO => Some((3, (h.len() >= 3).then(|| 3 + h[2] as usize))),
        _ => None,
    }
}

impl Deframer {
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_PACKET],
            kind: 0,
            len: 0,
            need: None,
            skip: 0,
            dropped: 0,
        }
    }

    /// Forgets a partial packet (after a reset or a baud rate change).
    pub fn reset(&mut self) {
        self.kind = 0;
        self.len = 0;
        self.need = None;
        self.skip = 0;
    }

    pub fn push(&mut self, b: u8) -> Push<'_> {
        if self.skip > 0 {
            self.skip -= 1;
            return Push::More;
        }
        if self.kind == 0 {
            if header(b, &[]).is_none() {
                self.dropped += 1;
                return Push::Dropped;
            }
            self.kind = b;
            self.len = 0;
            self.need = None;
            return Push::More;
        }
        self.buf[self.len] = b;
        self.len += 1;
        if self.need.is_none() {
            let (hlen, total) = header(self.kind, &self.buf[..self.len]).unwrap_or((0, None));
            if self.len < hlen {
                return Push::More;
            }
            let total = total.unwrap_or(self.len);
            if total > MAX_PACKET {
                self.skip = total - self.len;
                self.kind = 0;
                self.dropped += 1;
                return Push::Dropped;
            }
            self.need = Some(total);
        }
        if Some(self.len) == self.need {
            let kind = self.kind;
            self.kind = 0;
            self.need = None;
            return Push::Packet(Packet {
                kind,
                data: &self.buf[..self.len],
            });
        }
        Push::More
    }
}
