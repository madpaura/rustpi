//! The clipboard virtual channel, `cliprdr` (MS-RDPECLIP), for plain text both ways.
//!
//! [`Clip`] is the server's side: it announces itself (capabilities, Monitor Ready), takes the
//! client's format lists and fetches the text when the client copies (so the desktop's
//! clipboard follows at once), and announces text when the desktop's clipboard changes and
//! hands it over when the client pastes. Text only (`CF_UNICODETEXT`); other formats are
//! ignored. Messages in and out are whole channel messages ([`crate::Session`] reassembles and
//! cuts them).

use alloc::string::String;
use alloc::vec::Vec;

use crate::wire::{Put, Reader, Res, to_utf16le, utf16le};

const MONITOR_READY: u16 = 0x0001;
const FORMAT_LIST: u16 = 0x0002;
const FORMAT_LIST_RESPONSE: u16 = 0x0003;
const FORMAT_DATA_REQUEST: u16 = 0x0004;
const FORMAT_DATA_RESPONSE: u16 = 0x0005;
const CLIP_CAPS: u16 = 0x0007;
const RESPONSE_OK: u16 = 0x0001;
const RESPONSE_FAIL: u16 = 0x0002;
/// `CF_UNICODETEXT`.
const UNICODE_TEXT: u32 = 13;
/// General capability flag: long format names.
const USE_LONG_FORMAT_NAMES: u32 = 0x0000_0002;

/// What the clipboard channel wants done.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    /// A message to send on the channel.
    Send(Vec<u8>),
    /// The client copied this text: put it on the desktop's clipboard.
    Text(String),
}

pub struct Clip {
    long_names: bool,
    /// The desktop's text, offered to the client.
    ours: Option<String>,
    /// We asked the client for its text.
    requested: bool,
}

fn pdu(t: u16, flags: u16, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + data.len());
    v.u16(t);
    v.u16(flags);
    v.u32(data.len() as u32);
    v.extend_from_slice(data);
    v
}

impl Default for Clip {
    fn default() -> Self {
        Self::new()
    }
}

impl Clip {
    pub fn new() -> Clip {
        Clip {
            long_names: false,
            ours: None,
            requested: false,
        }
    }

    /// The first messages: our capabilities (long format names) and Monitor Ready.
    pub fn start(&self) -> Vec<Vec<u8>> {
        let mut caps = Vec::new();
        caps.u16(1); // one capability set
        caps.u16(0);
        caps.u16(1); // CB_CAPSTYPE_GENERAL
        caps.u16(12);
        caps.u32(2); // version 2
        caps.u32(USE_LONG_FORMAT_NAMES);
        alloc::vec![pdu(CLIP_CAPS, 0, &caps), pdu(MONITOR_READY, 0, &[])]
    }

    /// A Format List announcing text (the form the client's capabilities allow).
    fn format_list(&self) -> Vec<u8> {
        let mut d = Vec::new();
        d.u32(UNICODE_TEXT);
        if self.long_names {
            d.u16(0); // empty name
        } else {
            d.extend_from_slice(&[0u8; 32]);
        }
        pdu(FORMAT_LIST, 0, &d)
    }

    /// The desktop's clipboard changed: announce it to the client.
    pub fn set_ours(&mut self, text: String) -> Vec<u8> {
        self.ours = Some(text);
        self.format_list()
    }

    /// A message from the client.
    pub fn message(&mut self, m: &[u8], out: &mut Vec<Out>) -> Res<()> {
        let mut r = Reader::new(m);
        let t = r.u16()?;
        let flags = r.u16()?;
        let len = r.u32()? as usize;
        let data = r.take(len.min(r.left()))?;
        match t {
            CLIP_CAPS => {
                let mut c = Reader::new(data);
                let n = c.u16()?;
                c.u16()?;
                for _ in 0..n {
                    let typ = c.u16()?;
                    let l = c.u16()? as usize;
                    let body = c.take(l.saturating_sub(4))?;
                    if typ == 1 && body.len() >= 8 {
                        let f = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                        self.long_names = f & USE_LONG_FORMAT_NAMES != 0;
                    }
                }
            }
            FORMAT_LIST => {
                out.push(Out::Send(pdu(FORMAT_LIST_RESPONSE, RESPONSE_OK, &[])));
                if self.has_text(data) {
                    self.requested = true;
                    let mut d = Vec::new();
                    d.u32(UNICODE_TEXT);
                    out.push(Out::Send(pdu(FORMAT_DATA_REQUEST, 0, &d)));
                }
            }
            FORMAT_DATA_REQUEST => {
                let want = Reader::new(data).u32()?;
                match (&self.ours, want) {
                    (Some(t), UNICODE_TEXT) => {
                        out.push(Out::Send(pdu(FORMAT_DATA_RESPONSE, RESPONSE_OK, &to_utf16le(t))))
                    }
                    _ => out.push(Out::Send(pdu(FORMAT_DATA_RESPONSE, RESPONSE_FAIL, &[]))),
                }
            }
            FORMAT_DATA_RESPONSE if self.requested => {
                self.requested = false;
                if flags & RESPONSE_OK != 0 {
                    out.push(Out::Text(utf16le(data)));
                }
            }
            FORMAT_LIST_RESPONSE | MONITOR_READY => {}
            _ => {}
        }
        Ok(())
    }

    /// Whether a Format List offers `CF_UNICODETEXT`.
    fn has_text(&self, data: &[u8]) -> bool {
        let mut r = Reader::new(data);
        if self.long_names {
            while r.left() >= 6 {
                let Ok(id) = r.u32() else { return false };
                if id == UNICODE_TEXT {
                    return true;
                }
                // The name: UTF-16 up to and with its NUL.
                loop {
                    match r.u16() {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(_) => return false,
                    }
                }
            }
            false
        } else {
            data.chunks(36).any(|c| c.len() >= 4 && u32::from_le_bytes([c[0], c[1], c[2], c[3]]) == UNICODE_TEXT)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(t: u16, flags: u16, d: &[u8]) -> Vec<u8> {
        pdu(t, flags, d)
    }

    #[test]
    fn the_client_copies_then_pastes() {
        let mut c = Clip::new();
        assert_eq!(c.start().len(), 2);
        let mut out = Vec::new();
        // Long names.
        let mut caps = Vec::new();
        for v in [1u16, 0, 1, 12] {
            caps.u16(v);
        }
        caps.u32(2);
        caps.u32(USE_LONG_FORMAT_NAMES);
        c.message(&msg(CLIP_CAPS, 0, &caps), &mut out).unwrap();
        assert!(c.long_names);
        // The client copied text (and a bitmap): we answer and ask for the text.
        let mut fl = Vec::new();
        fl.u32(2);
        fl.extend(to_utf16le(""));
        fl.u32(13);
        fl.extend(to_utf16le(""));
        c.message(&msg(FORMAT_LIST, 0, &fl), &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[1], Out::Send(msg(FORMAT_DATA_REQUEST, 0, &[13, 0, 0, 0])));
        out.clear();
        c.message(&msg(FORMAT_DATA_RESPONSE, RESPONSE_OK, &to_utf16le("héllo")), &mut out).unwrap();
        assert_eq!(out, vec_text("héllo"));
        // The desktop copies: announced, and handed over when asked.
        let fl = c.set_ours("from the pi".into());
        assert_eq!(&fl[..2], &FORMAT_LIST.to_le_bytes());
        out.clear();
        c.message(&msg(FORMAT_DATA_REQUEST, 0, &[13, 0, 0, 0]), &mut out).unwrap();
        assert_eq!(out, alloc::vec![Out::Send(msg(FORMAT_DATA_RESPONSE, RESPONSE_OK, &to_utf16le("from the pi")))]);
        // A format we do not have.
        out.clear();
        c.message(&msg(FORMAT_DATA_REQUEST, 0, &[8, 0, 0, 0]), &mut out).unwrap();
        assert_eq!(out, alloc::vec![Out::Send(msg(FORMAT_DATA_RESPONSE, RESPONSE_FAIL, &[]))]);
    }

    fn vec_text(s: &str) -> Vec<Out> {
        alloc::vec![Out::Text(String::from(s))]
    }

    #[test]
    fn short_names_and_garbage() {
        let mut c = Clip::new();
        let mut out = Vec::new();
        let mut fl = alloc::vec![0u8; 36];
        fl[0] = 13;
        c.message(&msg(FORMAT_LIST, 0, &fl), &mut out).unwrap();
        assert_eq!(out.len(), 2);
        let mut x = 3u64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let b: Vec<u8> = (0..(x % 60) as usize).map(|i| (x >> (i % 8 * 8)) as u8).collect();
            let _ = c.message(&b, &mut out);
        }
    }
}
