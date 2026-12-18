//! The remote desktop server's settings file (`/data/etc/rdpd.conf`), and its password.
//!
//! ```text
//! # Remote desktop (RDP)
//! enabled = yes
//! password = pbkdf2-sha256$100000$<salt, 32 hex>$<hash, 64 hex>
//! ```
//!
//! The password is never stored, only a PBKDF2-HMAC-SHA-256 hash of it with a random salt
//! (100 000 iterations: about 0.2 s on a Raspberry Pi 4, per attempt). Checking compares in
//! constant time. Lines this module does not know are kept as they are when Settings rewrites
//! the file ([`edit`]).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_crypto::ct;
use vibe_crypto::kdf::pbkdf2_sha256;

pub const PATH: &str = "/data/etc/rdpd.conf";
pub const ITERATIONS: u32 = 100_000;
/// Shortest password accepted.
pub const MIN_PASSWORD: usize = 6;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conf {
    pub enabled: bool,
    /// The stored hash line's value (`None`: no password set: nobody can log in).
    pub password: Option<String>,
}

/// Reads the file's text (unknown keys and bad lines are ignored).
pub fn parse(text: &str) -> Conf {
    let mut c = Conf::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match (k.trim(), v.trim()) {
            ("enabled", v) => c.enabled = matches!(v, "yes" | "true" | "on" | "1"),
            ("password", v) if v.starts_with("pbkdf2-sha256$") => {
                c.password = Some(String::from(v))
            }
            _ => {}
        }
    }
    c
}

/// The file's text with `enabled` and/or `password` replaced (or added); every other line
/// kept.
pub fn edit(text: &str, enabled: Option<bool>, password: Option<&str>) -> String {
    let mut out = String::new();
    let (mut saw_e, mut saw_p) = (false, false);
    for line in text.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim());
        match key {
            Some("enabled") if enabled.is_some() => {
                saw_e = true;
                out += &format!("enabled = {}\n", if enabled == Some(true) { "yes" } else { "no" });
            }
            Some("password") if password.is_some() => {
                saw_p = true;
                out += &format!("password = {}\n", password.unwrap_or(""));
            }
            _ => {
                out += line;
                out.push('\n');
            }
        }
    }
    if text.is_empty() {
        out += "# Remote desktop (RDP): Settings -> Remote Login\n";
    }
    if let (Some(e), false) = (enabled, saw_e) {
        out += &format!("enabled = {}\n", if e { "yes" } else { "no" });
    }
    if let (Some(p), false) = (password, saw_p) {
        out += &format!("password = {p}\n");
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(core::str::from_utf8(c).ok()?, 16).ok())
        .collect()
}

/// The stored form of `password` with `salt` (16 random bytes).
pub fn hash(password: &str, salt: &[u8; 16]) -> String {
    let mut out = [0u8; 32];
    pbkdf2_sha256(password.as_bytes(), salt, ITERATIONS, &mut out);
    format!("pbkdf2-sha256${}${}${}", ITERATIONS, hex(salt), hex(&out))
}

/// Whether `password` matches the stored form `stored` (false for a malformed one).
pub fn verify(stored: &str, password: &str) -> bool {
    let mut parts = stored.split('$');
    let (Some("pbkdf2-sha256"), Some(n), Some(salt), Some(want), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    let (Ok(n), Some(salt), Some(want)) = (n.parse::<u32>(), unhex(salt), unhex(want)) else {
        return false;
    };
    if want.len() != 32 || !(1000..=10_000_000).contains(&n) {
        return false;
    }
    let mut got = [0u8; 32];
    pbkdf2_sha256(password.as_bytes(), &salt, n, &mut got);
    ct::eq_bytes(&got, &want).into_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_passwords() {
        let h = hash("correct horse", &[7; 16]);
        assert!(verify(&h, "correct horse"));
        assert!(!verify(&h, "correct horsE"));
        assert!(!verify("pbkdf2-sha256$10$aa$bb", "x"));
        assert!(!verify("garbage", "x"));
        let text = edit("", Some(true), Some(&h));
        let c = parse(&text);
        assert_eq!(c, Conf { enabled: true, password: Some(h.clone()) });
        // Other lines survive an edit.
        let t2 = edit(&format!("{text}port = 3389\n"), Some(false), None);
        assert!(t2.contains("port = 3389\n"));
        assert_eq!(parse(&t2), Conf { enabled: false, password: Some(h) });
    }
}
