//! ONVIF WS-Discovery: the probe sent to 239.255.255.250:3702 and the answers' service
//! addresses and names. Answers are untrusted text: only bounded fields are read from them.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub const MULTICAST: [u8; 4] = [239, 255, 255, 250];
pub const PORT: u16 = 3702;

/// A probe for network video transmitters; `id` is a random UUID string.
pub fn probe(id: &str) -> Vec<u8> {
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" "#,
            r#"xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" "#,
            r#"xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" "#,
            r#"xmlns:dn="http://www.onvif.org/ver10/network/wsdl">"#,
            r#"<e:Header><w:MessageID>uuid:{}</w:MessageID>"#,
            r#"<w:To e:mustUnderstand="true">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>"#,
            r#"<w:Action e:mustUnderstand="true">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>"#,
            r#"</e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"#
        ),
        id
    )
    .into_bytes()
}

/// What an answer says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// Host of the first service address (`http://HOST:PORT/...`).
    pub host: String,
    /// `onvif://www.onvif.org/name/...` and `.../hardware/...`, URL-decoded.
    pub name: String,
    pub hardware: String,
}

/// The text of the first element whose name ends with `:tag` or is `tag`.
fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let mut rest = xml;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let end = rest.find('>')?;
        let name = rest[..end].split_whitespace().next().unwrap_or("");
        if !name.starts_with('/') && (name == tag || name.rsplit(':').next() == Some(tag)) {
            let body = &rest[end + 1..];
            let close = body.find("</")?;
            return Some(&body[..close]);
        }
        rest = &rest[end + 1..];
    }
    None
}

/// `%XX` decoded, anything but printable ASCII shown as `?`, at most 64 characters.
fn unescape(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() && out.len() < 64 {
        let (v, n) = match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => (h << 4 | l, 3),
            (c, _, _) => (c, 1),
        };
        out.push(if v.is_ascii_graphic() || v == b' ' { v as char } else { '?' });
        i += n;
    }
    out
}

/// Reads an answer (`None` if it is not a ProbeMatch with an http service address).
pub fn parse(answer: &[u8]) -> Option<Found> {
    let xml = core::str::from_utf8(answer.get(..answer.len().min(64 * 1024))?).ok()?;
    element(xml, "ProbeMatch")?;
    let xaddr = element(xml, "XAddrs")?.split_whitespace().find(|a| a.starts_with("http://"))?;
    let host = xaddr["http://".len()..].split(['/', ':']).next()?;
    if host.is_empty() || host.len() > 64 || !host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-') {
        return None;
    }
    let mut f = Found { host: String::from(host), ..Found::default() };
    for scope in element(xml, "Scopes").unwrap_or("").split_whitespace() {
        let field = |prefix: &str| scope.strip_prefix(prefix).map(unescape);
        if let Some(v) = field("onvif://www.onvif.org/name/") {
            f.name = v;
        } else if let Some(v) = field("onvif://www.onvif.org/hardware/") {
            f.hardware = v;
        }
    }
    Some(f)
}
