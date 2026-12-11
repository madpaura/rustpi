//! Microchip LAN7800 (the Raspberry Pi 3 Model B+'s LAN7515 Ethernet half) bulk framing.
//!
//! Received: each frame in a bulk-IN transfer follows a 10-byte header (command words A and B,
//! 32 bits each, and C, 16 bits, little-endian); A carries the frame's length (its CRC included)
//! and an error summary. Frames are packed so that each header plus its frame and padding is a
//! multiple of 4 bytes. Sent: each frame follows two command words, A with the length and "add
//! the CRC", B zero (no segmentation offload, no VLAN insertion).
//!
//! The layout is the one Linux's `lan78xx` driver uses (`lan78xx_rx`, `lan78xx_tx_prep`).

/// Received frame header: command words A, B (32 bits) and C (16 bits).
pub const RX_HEADER: usize = 10;
/// Sent frame header: command words A and B.
pub const TX_HEADER: usize = 8;

/// RX command A: frame length (CRC included).
const RX_CMD_A_LEN: u32 = 0x0000_3fff;
/// RX command A: receive error detected (CRC, alignment, runt, too long...).
const RX_CMD_A_RED: u32 = 0x0040_0000;
/// TX command A: frame length.
const TX_CMD_A_LEN: u32 = 0x000f_ffff;
/// TX command A: the MAC appends the CRC.
const TX_CMD_A_FCS: u32 = 0x0040_0000;

/// Shortest frame worth handing on: an Ethernet header.
const MIN_FRAME: usize = 14;

/// The header for sending a frame of `len` bytes (without CRC).
pub fn tx_header(len: usize) -> [u8; TX_HEADER] {
    let a = (len as u32 & TX_CMD_A_LEN) | TX_CMD_A_FCS;
    let mut h = [0u8; TX_HEADER];
    h[..4].copy_from_slice(&a.to_le_bytes());
    h
}

/// One record of a received transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rx<'a> {
    /// A good frame, without its CRC.
    Frame(&'a [u8]),
    /// A frame the chip flagged as bad, or too short or too long to be one: dropped.
    Bad,
}

/// The records of one bulk-IN transfer, in order. Stops at the end, or at a header that does
/// not fit (the rest is not trusted).
pub struct RxFrames<'a> {
    rest: &'a [u8],
    max_frame: usize,
}

/// Splits `transfer` into frames; frames longer than `max_frame` (without CRC) are [`Rx::Bad`].
pub fn rx_frames(transfer: &[u8], max_frame: usize) -> RxFrames<'_> {
    RxFrames {
        rest: transfer,
        max_frame,
    }
}

impl<'a> Iterator for RxFrames<'a> {
    type Item = Rx<'a>;

    fn next(&mut self) -> Option<Rx<'a>> {
        let b = self.rest;
        if b.len() < RX_HEADER {
            self.rest = &[];
            return None;
        }
        let a = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let len = (a & RX_CMD_A_LEN) as usize;
        if RX_HEADER + len > b.len() {
            self.rest = &[];
            return None;
        }
        let frame = &b[RX_HEADER..RX_HEADER + len];
        // Header + frame + padding is a multiple of 4.
        let used = (RX_HEADER + len).next_multiple_of(4);
        self.rest = &b[used.min(b.len())..];
        let good = a & RX_CMD_A_RED == 0 && len >= MIN_FRAME + 4 && len - 4 <= self.max_frame;
        Some(if good {
            Rx::Frame(&frame[..len - 4])
        } else {
            Rx::Bad
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One received record: header for `frame` + 4 CRC bytes, then padding to 4.
    fn record(out: &mut [u8], at: usize, frame: &[u8], flags: u32) -> usize {
        let len = frame.len() + 4;
        let a = len as u32 | flags;
        out[at..at + 4].copy_from_slice(&a.to_le_bytes());
        out[at + 4..at + 10].fill(0xee);
        out[at + 10..at + 10 + frame.len()].copy_from_slice(frame);
        out[at + 10 + frame.len()..at + 10 + len].copy_from_slice(&[0xc1, 0xc2, 0xc3, 0xc4]);
        at + (10 + len).next_multiple_of(4)
    }

    #[test]
    fn tx_header_layout() {
        assert_eq!(tx_header(60), [60, 0, 0x40, 0, 0, 0, 0, 0]);
        assert_eq!(tx_header(1514), [0xea, 0x05, 0x40, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn two_frames_with_padding() {
        let mut buf = [0u8; 256];
        let f1: [u8; 60] = core::array::from_fn(|i| i as u8);
        let f2: [u8; 61] = core::array::from_fn(|i| 100 + i as u8);
        let mut at = record(&mut buf, 0, &f1, 0);
        assert_eq!(at, 76); // 10 + 64 = 74, padded to 76
        at = record(&mut buf, at, &f2, 0);
        let got: [Option<Rx>; 3] = {
            let mut it = rx_frames(&buf[..at], 1518);
            [it.next(), it.next(), it.next()]
        };
        assert_eq!(got, [Some(Rx::Frame(&f1)), Some(Rx::Frame(&f2)), None]);
    }

    #[test]
    fn last_frame_without_padding_is_kept() {
        let mut buf = [0u8; 128];
        let f: [u8; 61] = [7; 61];
        record(&mut buf, 0, &f, 0);
        // The transfer ends right after the CRC (75 bytes), before the padding.
        let mut it = rx_frames(&buf[..75], 1518);
        assert_eq!(it.next(), Some(Rx::Frame(&f)));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn errors_and_limits() {
        let mut buf = [0u8; 4096];
        let ok = [1u8; 60];
        let mut at = record(&mut buf, 0, &ok, RX_CMD_A_RED);
        at = record(&mut buf, at, &[2u8; 10], 0); // shorter than an Ethernet header
        at = record(&mut buf, at, &[3u8; 1600], 0); // longer than allowed
        at = record(&mut buf, at, &ok, 0);
        let mut it = rx_frames(&buf[..at], 1518);
        assert_eq!(it.next(), Some(Rx::Bad));
        assert_eq!(it.next(), Some(Rx::Bad));
        assert_eq!(it.next(), Some(Rx::Bad));
        assert_eq!(it.next(), Some(Rx::Frame(&ok)));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn truncated_and_hostile_input() {
        let mut buf = [0u8; 128];
        let at = record(&mut buf, 0, &[9u8; 60], 0);
        // Cut inside the frame: nothing is delivered, nothing panics.
        assert_eq!(rx_frames(&buf[..40], 1518).next(), None);
        // Under a header, empty.
        assert_eq!(rx_frames(&buf[..9], 1518).next(), None);
        assert_eq!(rx_frames(&[], 1518).next(), None);
        // A length of zero: one bad record, then the rest.
        let mut z = [0u8; 12];
        z[..4].copy_from_slice(&0u32.to_le_bytes());
        let mut it = rx_frames(&z, 1518);
        assert_eq!(it.next(), Some(Rx::Bad));
        assert_eq!(it.next(), None);
        // Every prefix of a valid transfer and every header value: no panic.
        for n in 0..=at {
            for _ in rx_frames(&buf[..n], 1518) {}
        }
        for v in (0..=u32::MAX).step_by(65_521) {
            buf[..4].copy_from_slice(&v.to_le_bytes());
            for _ in rx_frames(&buf[..at], 1518) {}
        }
    }
}
