use super::*;
use alloc::vec::Vec;

/// Writes `len` bits of `code` into a bit vector.
fn put(bits: &mut Vec<bool>, code: u32, len: u8) {
    for k in (0..len as u32).rev() {
        bits.push((code >> k) & 1 != 0);
    }
}

fn pack(bits: &[bool]) -> Vec<u8> {
    let mut out = alloc::vec![0u8; bits.len().div_ceil(8)];
    for (i, &b) in bits.iter().enumerate() {
        if b {
            out[i / 8] |= 0x80 >> (i % 8);
        }
    }
    out
}

#[test]
fn bit_reader() {
    let mut b = bits::Bits::new(&[0b1011_0011, 0xff, 0x01]);
    assert_eq!(b.read(3).unwrap(), 0b101);
    assert_eq!(b.read(7).unwrap(), 0b100_1111);
    assert!(b.bit().unwrap());
    assert_eq!(b.left(), 13);
    b.align();
    assert_eq!(b.read(8).unwrap(), 1);
    assert_eq!(b.read(1), Err(Error::Truncated));
}

#[test]
fn every_codeword_decodes_to_its_symbol() {
    let mut books = Vec::new();
    books.push((tables::SF_CODES.to_vec(), &tables::SF_BITS[..]));
    for (codes, lens) in tables::SPECTRAL.iter() {
        books.push((codes.iter().map(|&c| c as u32).collect(), lens));
    }
    for (codes, lens) in books {
        let book = huffman::Book::new(codes.iter().copied(), lens);
        let mut bits = Vec::new();
        for (c, &l) in codes.iter().zip(lens) {
            put(&mut bits, *c, l);
        }
        let bytes = pack(&bits);
        let mut r = bits::Bits::new(&bytes);
        for sym in 0..codes.len() {
            assert_eq!(book.decode(&mut r).unwrap(), sym);
        }
    }
}

#[test]
fn windows_reconstruct_perfectly() {
    // Princen-Bradley: w[n]^2 + w[N/2 - 1 - n]^2 = 1 for a rising half and its mirror.
    for w in [
        sine_window(2048),
        kbd_window(2048, 4.0),
        sine_window(256),
        kbd_window(256, 6.0),
    ] {
        let h = w.len();
        for n in 0..h {
            let s = w[n] * w[n] + w[h - 1 - n] * w[h - 1 - n];
            assert!((s - 1.0).abs() < 1e-5, "{n}: {s}");
        }
    }
}

#[test]
fn silence_decodes_to_silence() {
    // A mono frame: SCE, tag 0, global gain 100, long window, max_sfb 0, no pulses, TNS or
    // gain control; then END.
    let mut bits = Vec::new();
    put(&mut bits, 0, 3);
    put(&mut bits, 0, 4);
    put(&mut bits, 100, 8);
    put(&mut bits, 0, 1); // reserved
    put(&mut bits, ONLY_LONG as u32, 2);
    put(&mut bits, 0, 1); // sine
    put(&mut bits, 0, 6); // max_sfb
    put(&mut bits, 0, 1); // prediction
    put(&mut bits, 0, 3); // pulse, tns, gain control
    put(&mut bits, 7, 3); // END
    let frame = pack(&bits);
    let mut d = Decoder::new(44100, 1);
    let mut out = Vec::new();
    assert_eq!(d.decode(&frame, &mut out), Ok(FRAME));
    assert_eq!(out.len(), FRAME);
    assert!(out.iter().all(|&v| v == 0));
    assert_eq!(
        d.decode(&[], &mut out),
        Err(Error::Malformed("a frame without channels"))
    );
}
