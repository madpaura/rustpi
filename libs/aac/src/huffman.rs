//! Huffman codebooks as binary trees, decoded a bit at a time (a codeword is at most 19 bits;
//! a frame holds a few thousand: cheap enough, and simple).

use alloc::vec;
use alloc::vec::Vec;

use crate::Error;
use crate::bits::Bits;

pub(crate) struct Book {
    /// Node `i`'s children for bit 0 and 1: another node (> 0), a symbol (`-(index + 1)`) or
    /// nothing (0; the root is never a child).
    nodes: Vec<[i32; 2]>,
}

impl Book {
    /// The book of codewords `codes[i]` of `lens[i]` bits for symbol `i`.
    pub fn new(codes: impl Iterator<Item = u32>, lens: &[u8]) -> Book {
        let mut nodes = vec![[0i32; 2]];
        for (sym, (code, &len)) in codes.zip(lens).enumerate() {
            let mut at = 0usize;
            for k in (0..len as u32).rev() {
                let bit = ((code >> k) & 1) as usize;
                if k == 0 {
                    nodes[at][bit] = -(sym as i32 + 1);
                } else {
                    if nodes[at][bit] <= 0 {
                        nodes.push([0, 0]);
                        let n = nodes.len() as i32 - 1;
                        nodes[at][bit] = n;
                    }
                    at = nodes[at][bit] as usize;
                }
            }
        }
        Book { nodes }
    }

    /// The next symbol.
    pub fn decode(&self, b: &mut Bits<'_>) -> Result<usize, Error> {
        let mut at = 0usize;
        loop {
            let next = self.nodes[at][b.bit()? as usize];
            if next < 0 {
                return Ok((-next - 1) as usize);
            }
            if next == 0 {
                return Err(Error::Malformed("no such Huffman codeword"));
            }
            at = next as usize;
        }
    }
}
