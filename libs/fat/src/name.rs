//! Names: long names (VFAT, UTF-16), short 8.3 names, the link between them.

use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;

/// Characters a short name may hold besides letters and digits.
const SHORT_EXTRA: &[u8] = b"!#$%&'()-@^_`{}~";

/// Checks a name for a directory entry: 1..=255 UTF-16 units, no control characters, none of
/// `"*/:<>?\|`, not `.` or `..`, no trailing dot or space (Windows would not open it).
pub fn check(name: &str) -> Result<(), Error> {
    let units = name.encode_utf16().count();
    if units == 0 || units > 255 || name == "." || name == ".." {
        return Err(Error::BadName);
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(Error::BadName);
    }
    if name
        .chars()
        .any(|c| (c as u32) < 0x20 || c == '\u{7f}' || "\"*/:<>?\\|".contains(c))
    {
        return Err(Error::BadName);
    }
    Ok(())
}

fn short_ok(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || SHORT_EXTRA.contains(&b)
}

/// The 11-byte short name for `name` when it is one exactly (upper case 8.3 of allowed
/// characters): then no long-name records are needed.
pub fn short_exact(name: &str) -> Option<[u8; 11]> {
    let (base, ext) = match name.rfind('.') {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => (name, ""),
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 || (name.contains('.') && ext.is_empty())
    {
        return None;
    }
    if !base.bytes().chain(ext.bytes()).all(short_ok) {
        return None;
    }
    let mut out = [b' '; 11];
    out[..base.len()].copy_from_slice(base.as_bytes());
    out[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    if out[0] == 0xe5 {
        out[0] = 0x05;
    }
    Some(out)
}

/// The basis of a generated short name (the FAT specification's steps): upper case, spaces and
/// leading dots dropped, other characters a short name cannot hold become `_`; base up to 8,
/// extension (after the last dot) up to 3. The flag says whether anything was lost.
pub fn short_basis(name: &str) -> ([u8; 11], bool) {
    let mut lossy = false;
    let trimmed = name.trim_start_matches('.');
    lossy |= trimmed.len() != name.len();
    let (base, ext) = match trimmed.rfind('.') {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => (trimmed, ""),
    };
    let conv = |s: &str, max: usize, lossy: &mut bool| {
        let mut v = Vec::new();
        for c in s.chars() {
            if c == ' ' || c == '.' {
                *lossy = true;
                continue;
            }
            let u = c.to_ascii_uppercase();
            let b = if u.is_ascii() && short_ok(u as u8) {
                u as u8
            } else {
                *lossy = true;
                b'_'
            };
            if u != c && !c.is_ascii_lowercase() {
                *lossy = true;
            }
            if v.len() < max {
                v.push(b);
            } else {
                *lossy = true;
            }
        }
        v
    };
    let b = conv(base, 8, &mut lossy);
    let e = conv(ext, 3, &mut lossy);
    // A name in mixed or lower case needs its long name to keep the case.
    lossy |= name.chars().any(|c| c.is_ascii_lowercase());
    let mut out = [b' '; 11];
    let b = if b.is_empty() { alloc::vec![b'_'] } else { b };
    out[..b.len()].copy_from_slice(&b);
    out[8..8 + e.len()].copy_from_slice(&e);
    if out[0] == 0xe5 {
        out[0] = 0x05;
    }
    (out, lossy)
}

/// `basis` with the numeric tail `~n` (the base shortened to make room).
pub fn with_tail(basis: &[u8; 11], n: u32) -> [u8; 11] {
    let tail = alloc::format!("~{n}");
    let base_len = basis[..8].iter().position(|&c| c == b' ').unwrap_or(8);
    let keep = base_len.min(8 - tail.len());
    let mut out = *basis;
    out[..8].fill(b' ');
    out[..keep].copy_from_slice(&basis[..keep]);
    out[keep..keep + tail.len()].copy_from_slice(tail.as_bytes());
    out
}

/// The checksum a long name's records carry of their short name.
pub fn checksum(short: &[u8; 11]) -> u8 {
    short.iter().fold(0u8, |s, &c| {
        ((s & 1) << 7).wrapping_add(s >> 1).wrapping_add(c)
    })
}

/// A short name for display: trimmed, joined with a dot, lower case where the entry's NT flags
/// say (byte 12: 0x08 the base, 0x10 the extension).
pub fn display_short(raw: &[u8], nt: u8) -> String {
    let mut base: Vec<u8> = raw[..8].to_vec();
    if base[0] == 0x05 {
        base[0] = 0xe5;
    }
    let trim = |v: &[u8]| -> String {
        let n = v.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
        v[..n]
            .iter()
            .map(|&c| if c < 0x80 { c as char } else { '_' })
            .collect()
    };
    let mut b = trim(&base);
    let mut e = trim(&raw[8..11]);
    if nt & 0x08 != 0 {
        b = b.to_ascii_lowercase();
    }
    if nt & 0x10 != 0 {
        e = e.to_ascii_lowercase();
    }
    if e.is_empty() {
        b
    } else {
        alloc::format!("{b}.{e}")
    }
}

/// A volume label (11 bytes, space padded, no dot between base and extension).
pub fn display_label(raw: &[u8]) -> String {
    let n = raw.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
    raw[..n]
        .iter()
        .map(|&c| if (0x20..0x80).contains(&c) { c as char } else { '_' })
        .collect()
}

/// A long name as its records' 13-unit parts: the name, a NUL, then 0xFFFF padding.
pub fn lfn_parts(name: &str) -> Vec<[u16; 13]> {
    let mut u: Vec<u16> = name.encode_utf16().collect();
    if !u.len().is_multiple_of(13) {
        u.push(0);
        while !u.len().is_multiple_of(13) {
            u.push(0xffff);
        }
    }
    u.chunks(13).map(|c| c.try_into().unwrap()).collect()
}

/// Whether two names are the same file name (case does not matter on FAT).
pub fn same(a: &str, b: &str) -> bool {
    let mut x = a.chars().flat_map(char::to_uppercase);
    let mut y = b.chars().flat_map(char::to_uppercase);
    loop {
        match (x.next(), y.next()) {
            (None, None) => return true,
            (Some(p), Some(q)) if p == q => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        assert_eq!(&short_exact("README.TXT").unwrap(), b"README  TXT");
        assert!(short_exact("readme.txt").is_none());
        assert!(short_exact("LONGFILENAME.TXT").is_none());
        let (b, lossy) = short_basis("My Holiday Photo.jpeg");
        assert_eq!(&b, b"MYHOLIDAJPE");
        assert!(lossy);
        assert_eq!(&with_tail(&b, 1), b"MYHOLI~1JPE");
        assert_eq!(&with_tail(&b, 12), b"MYHOL~12JPE");
        assert_eq!(display_short(b"README  TXT", 0x18), "readme.txt");
        assert!(same("Ärger.txt", "äRGER.TXT"));
    }

    #[test]
    fn checksum_of_known_name() {
        // "FILENAME.TXT" (an often quoted example's value).
        let s = *b"FILENAMETXT";
        let c = checksum(&s);
        assert_eq!(
            c,
            s.iter()
                .fold(0u8, |s, &b| s.rotate_right(1).wrapping_add(b))
        );
    }

    #[test]
    fn names_refused() {
        for n in ["", ".", "..", "a/b", "x:y", "trail.", "trail ", "\u{1}"] {
            assert_eq!(check(n), Err(Error::BadName), "{n:?}");
        }
        assert!(check("ok name.tar.gz").is_ok());
    }
}
