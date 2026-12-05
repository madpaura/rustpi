//! Broadcom `.hcd` firmware patch files: a sequence of HCI commands (opcode, length,
//! parameters), almost all Write RAM, ending with Launch RAM; sent one by one after Download
//! Minidriver.

use crate::le16;

/// One record: the command and its parameters.
#[derive(Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub opcode: u16,
    pub params: &'a [u8],
}

/// The records of `file`; `Err(offset)` at a truncated record.
pub fn records(file: &[u8]) -> impl Iterator<Item = Result<Record<'_>, usize>> {
    let mut at = 0;
    let mut bad = false;
    core::iter::from_fn(move || {
        if bad || at >= file.len() {
            return None;
        }
        let rec = le16(file, at).zip(file.get(at + 2)).and_then(|(op, &len)| {
            file.get(at + 3..at + 3 + len as usize)
                .map(|p| (op, p, 3 + len as usize))
        });
        match rec {
            Some((opcode, params, n)) => {
                at += n;
                Some(Ok(Record { opcode, params }))
            }
            None => {
                bad = true;
                Some(Err(at))
            }
        }
    })
}

/// Checks a whole file: every record complete, at least one. Returns the record count.
pub fn validate(file: &[u8]) -> Result<usize, usize> {
    let mut n = 0;
    for r in records(file) {
        r?;
        n += 1;
    }
    if n == 0 { Err(0) } else { Ok(n) }
}
