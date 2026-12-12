//! HTTP login as RTSP uses it (RFC 2617): the server's challenges (`WWW-Authenticate`) and the
//! `Authorization` answer. Digest is preferred: Basic sends the password itself (base64), and
//! is used only when it is the one scheme offered.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::md5;

/// A user name and password, wiped when dropped.
pub struct Credentials {
    pub user: String,
    password: Vec<u8>,
}

impl Credentials {
    pub fn new(user: &str, password: &[u8]) -> Credentials {
        Credentials { user: String::from(user), password: password.to_vec() }
    }

    pub fn password(&self) -> &[u8] {
        &self.password
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        for b in self.password.iter_mut() {
            // SAFETY: `b` is a valid, aligned reference into our own buffer; the volatile write
            // only keeps the compiler from dropping the wipe as a dead store.
            unsafe { core::ptr::write_volatile(b, 0) };
        }
    }
}

/// A server's challenge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Challenge {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String>, qop_auth: bool, md5_sess: bool },
}

/// The value after `key=` in a challenge's parameters (quoted or not).
fn param(s: &str, key: &str) -> Option<String> {
    let mut rest = s;
    loop {
        rest = rest.trim_start_matches([' ', ',']);
        if rest.is_empty() {
            return None;
        }
        let eq = rest.find('=')?;
        let k = rest[..eq].trim();
        let after = &rest[eq + 1..];
        let (v, next) = if let Some(q) = after.strip_prefix('"') {
            // Quoted: up to the closing quote (backslash escapes).
            let mut v = String::new();
            let mut esc = false;
            let mut end = None;
            for (i, c) in q.char_indices() {
                if esc {
                    v.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    end = Some(i);
                    break;
                } else {
                    v.push(c);
                }
            }
            let end = end?;
            (v, &q[end + 1..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (String::from(after[..end].trim()), &after[end..])
        };
        if k.eq_ignore_ascii_case(key) {
            return Some(v);
        }
        rest = next;
    }
}

/// Reads one `WWW-Authenticate` value; `None` for schemes we do not speak.
pub fn parse_challenge(v: &str) -> Option<Challenge> {
    let v = v.trim();
    let (scheme, rest) = v.split_once(' ').unwrap_or((v, ""));
    if scheme.eq_ignore_ascii_case("basic") {
        return Some(Challenge::Basic);
    }
    if !scheme.eq_ignore_ascii_case("digest") {
        return None;
    }
    let algorithm = param(rest, "algorithm").unwrap_or_else(|| String::from("MD5"));
    let md5_sess = if algorithm.eq_ignore_ascii_case("md5-sess") {
        true
    } else if algorithm.eq_ignore_ascii_case("md5") {
        false
    } else {
        return None; // SHA-256 digests: not offered by the cameras seen
    };
    let qop = param(rest, "qop");
    let qop_auth = qop.as_deref().is_some_and(|q| q.split(',').any(|t| t.trim().eq_ignore_ascii_case("auth")));
    if qop.is_some() && !qop_auth {
        return None; // auth-int only
    }
    Some(Challenge::Digest {
        realm: param(rest, "realm")?,
        nonce: param(rest, "nonce")?,
        opaque: param(rest, "opaque"),
        qop_auth,
        md5_sess,
    })
}

/// The best of several challenges: Digest over Basic.
pub fn choose(challenges: &[Challenge]) -> Option<&Challenge> {
    challenges.iter().find(|c| matches!(c, Challenge::Digest { .. })).or_else(|| challenges.first())
}

/// The `Authorization` value answering `c` for `method uri`. `nc` counts the requests made
/// with this nonce (from 1), `cnonce` is the client's random nonce (hex), both used with
/// `qop=auth` only.
pub fn answer(c: &Challenge, cred: &Credentials, method: &str, uri: &str, nc: u32, cnonce: &str) -> String {
    match c {
        Challenge::Basic => {
            let mut raw = Vec::with_capacity(cred.user.len() + 1 + cred.password.len());
            raw.extend_from_slice(cred.user.as_bytes());
            raw.push(b':');
            raw.extend_from_slice(&cred.password);
            let enc = crate::base64::encode(&raw);
            for b in raw.iter_mut() {
                // SAFETY: as in `Credentials::drop`.
                unsafe { core::ptr::write_volatile(b, 0) };
            }
            format!("Basic {}", core::str::from_utf8(&enc).unwrap_or(""))
        }
        Challenge::Digest { realm, nonce, opaque, qop_auth, md5_sess } => {
            let mut ha1 = md5::digest(&[cred.user.as_bytes(), b":", realm.as_bytes(), b":", &cred.password]);
            if *md5_sess {
                let h = md5::hex(&ha1);
                ha1 = md5::digest(&[&h, b":", nonce.as_bytes(), b":", cnonce.as_bytes()]);
            }
            let ha1 = md5::hex(&ha1);
            let ha2 = md5::hex(&md5::digest(&[method.as_bytes(), b":", uri.as_bytes()]));
            let ncs = format!("{nc:08x}");
            let response = if *qop_auth {
                md5::digest(&[&ha1, b":", nonce.as_bytes(), b":", ncs.as_bytes(), b":", cnonce.as_bytes(), b":auth:", &ha2])
            } else {
                md5::digest(&[&ha1, b":", nonce.as_bytes(), b":", &ha2])
            };
            let response = md5::hex(&response);
            let response = core::str::from_utf8(&response).unwrap_or("");
            let mut s = format!(
                "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\"",
                cred.user, realm, nonce, uri, response
            );
            if *md5_sess {
                s.push_str(", algorithm=MD5-sess");
            }
            if *qop_auth {
                s.push_str(&format!(", qop=auth, nc={ncs}, cnonce=\"{cnonce}\""));
            }
            if let Some(o) = opaque {
                s.push_str(&format!(", opaque=\"{o}\""));
            }
            s
        }
    }
}
