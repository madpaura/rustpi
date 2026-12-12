//! IPv4 reassembly (RFC 791), deliberately small: UDP datagrams only (TCP never needs it: we
//! announce our MSS), at most [`MAX_DATAGRAM`] bytes each, [`MAX_IN_FLIGHT`] being put
//! together at once, each forgotten [`TIMEOUT`] after its first piece. Overlapping pieces
//! drop the whole datagram (RFC 5722's rule for IPv6, the safe one), as does anything past the
//! limits. What prompted it: an ONVIF camera's 2.7 KB WS-Discovery answer arrives in two
//! fragments. Expiry is lazy (checked when a fragment arrives): an idle network takes no
//! wake-ups, and the table is bounded anyway.

use alloc::vec::Vec;

use crate::addr::Ipv4Addr;

pub const MAX_DATAGRAM: usize = 8 * 1024;
pub const MAX_IN_FLIGHT: usize = 4;
pub const TIMEOUT: u64 = 2_000_000_000;

struct Partial {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    id: u16,
    data: Vec<u8>,
    /// Byte ranges received, `[start, end)`, unordered and disjoint.
    have: Vec<(usize, usize)>,
    /// The datagram's length, once the last piece came.
    total: Option<usize>,
    expires: u64,
}

impl Partial {
    fn complete(&self) -> bool {
        let Some(total) = self.total else { return false };
        let got: usize = self.have.iter().map(|(s, e)| e - s).sum();
        got == total
    }
}

/// Why a piece was not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
    /// Not UDP.
    Protocol,
    /// Misaligned, overlapping, past the size limit or contradicting the end.
    Malformed,
    /// The table is full, or memory could not be had.
    NoRoom,
}

#[derive(Default)]
pub struct Reassembly {
    parts: Vec<Partial>,
    /// Datagrams forgotten unfinished.
    pub expired: u64,
}

impl Reassembly {
    pub fn new() -> Reassembly {
        Reassembly::default()
    }

    /// Datagrams being put together.
    pub fn in_flight(&self) -> usize {
        self.parts.len()
    }

    /// Takes one fragment: `offset` in bytes, `more` its MF flag, `payload` its data. Returns
    /// the whole datagram's payload when this piece completes it.
    #[allow(clippy::too_many_arguments)]
    pub fn input(
        &mut self,
        src: Ipv4Addr,
        dst: Ipv4Addr,
        proto: u8,
        id: u16,
        offset: usize,
        more: bool,
        payload: &[u8],
        now: u64,
    ) -> Result<Option<Vec<u8>>, Drop> {
        let before = self.parts.len();
        self.parts.retain(|p| p.expires > now);
        self.expired += (before - self.parts.len()) as u64;
        if proto != crate::wire::ipv4::PROTO_UDP {
            return Err(Drop::Protocol);
        }
        let end = offset + payload.len();
        if (more && !payload.len().is_multiple_of(8)) || payload.is_empty() || end > MAX_DATAGRAM {
            self.forget(src, dst, proto, id);
            return Err(Drop::Malformed);
        }
        let i = match self.parts.iter().position(|p| p.src == src && p.dst == dst && p.proto == proto && p.id == id) {
            Some(i) => i,
            None => {
                if self.parts.len() >= MAX_IN_FLIGHT {
                    return Err(Drop::NoRoom);
                }
                self.parts.push(Partial { src, dst, proto, id, data: Vec::new(), have: Vec::new(), total: None, expires: now + TIMEOUT });
                self.parts.len() - 1
            }
        };
        let p = &mut self.parts[i];
        let bad = p.have.iter().any(|&(s, e)| offset < e && s < end)
            || p.total.is_some_and(|t| end > t || (!more && end != t))
            || (!more && p.have.iter().any(|&(_, e)| e > end));
        if bad {
            self.parts.swap_remove(i);
            return Err(Drop::Malformed);
        }
        if p.data.len() < end {
            if p.data.try_reserve(end - p.data.len()).is_err() {
                self.parts.swap_remove(i);
                return Err(Drop::NoRoom);
            }
            p.data.resize(end, 0);
        }
        p.data[offset..end].copy_from_slice(payload);
        if p.have.try_reserve(1).is_err() {
            self.parts.swap_remove(i);
            return Err(Drop::NoRoom);
        }
        p.have.push((offset, end));
        if !more {
            p.total = Some(end);
        }
        if p.complete() {
            let p = self.parts.swap_remove(i);
            return Ok(Some(p.data));
        }
        Ok(None)
    }

    fn forget(&mut self, src: Ipv4Addr, dst: Ipv4Addr, proto: u8, id: u16) {
        self.parts.retain(|p| !(p.src == src && p.dst == dst && p.proto == proto && p.id == id));
    }

    /// Forgets everything (the interface went down).
    pub fn clear(&mut self) {
        self.parts.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ipv4::PROTO_UDP;

    const A: Ipv4Addr = Ipv4Addr([10, 0, 0, 1]);
    const B: Ipv4Addr = Ipv4Addr([10, 0, 0, 2]);

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + 3) as u8).collect()
    }

    #[test]
    fn pieces_in_any_order_make_the_datagram() {
        let d = data(2700);
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
            let mut r = Reassembly::new();
            let pieces = [(0, true, &d[..1480]), (1480, true, &d[1480..2400]), (2400, false, &d[2400..])];
            let mut out = None;
            for k in order {
                let (o, m, p) = pieces[k];
                out = r.input(A, B, PROTO_UDP, 7, o, m, p, 0).unwrap().or(out);
            }
            assert_eq!(out.as_deref(), Some(&d[..]));
            assert_eq!(r.in_flight(), 0);
        }
    }

    #[test]
    fn limits_and_bad_pieces() {
        let d = data(4000);
        let mut r = Reassembly::new();
        // Not UDP.
        assert_eq!(r.input(A, B, 6, 1, 0, true, &d[..1480], 0), Err(Drop::Protocol));
        // A middle piece not a multiple of 8.
        assert_eq!(r.input(A, B, PROTO_UDP, 1, 0, true, &d[..1001], 0), Err(Drop::Malformed));
        // Past the size limit.
        assert_eq!(r.input(A, B, PROTO_UDP, 1, MAX_DATAGRAM - 8, true, &d[..16], 0), Err(Drop::Malformed));
        // Overlap drops the whole datagram.
        assert_eq!(r.input(A, B, PROTO_UDP, 2, 0, true, &d[..1480], 0), Ok(None));
        assert_eq!(r.input(A, B, PROTO_UDP, 2, 1472, false, &d[..100], 0), Err(Drop::Malformed));
        assert_eq!(r.in_flight(), 0);
        // A second "last" piece ending elsewhere.
        assert_eq!(r.input(A, B, PROTO_UDP, 3, 1480, false, &d[..100], 0), Ok(None));
        assert_eq!(r.input(A, B, PROTO_UDP, 3, 2000, false, &d[..8], 0), Err(Drop::Malformed));
        // At most four at once; others are refused, not evicting.
        for id in 10..14 {
            assert_eq!(r.input(A, B, PROTO_UDP, id, 0, true, &d[..8], 0), Ok(None));
        }
        assert_eq!(r.input(A, B, PROTO_UDP, 20, 0, true, &d[..8], 0), Err(Drop::NoRoom));
        // Unfinished ones expire.
        assert_eq!(r.input(A, B, PROTO_UDP, 21, 0, true, &d[..8], TIMEOUT + 1), Ok(None));
        assert_eq!(r.in_flight(), 1);
        assert_eq!(r.expired, 4);
        // Same id from another host is another datagram.
        assert_eq!(r.input(B, A, PROTO_UDP, 21, 8, false, &d[..8], TIMEOUT + 1), Ok(None));
        assert_eq!(r.in_flight(), 2);
    }
}
