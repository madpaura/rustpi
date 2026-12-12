//! ONVIF over HTTP (SOAP 1.2) for pan/tilt: the WS-Security login (a UsernameToken with a
//! SHA-1 password digest, as ONVIF devices require), the requests (the media profiles, the PTZ
//! presets, continuous moves, stop, go to a preset) and reading the answers. Answers are
//! untrusted text: only bounded attribute values and element texts are taken from them.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::{base64, sha1};

pub const PORT: u16 = 2020;
pub const PATH: &str = "/onvif/service";
const MEDIA: &str = "http://www.onvif.org/ver10/media/wsdl";
const PTZ: &str = "http://www.onvif.org/ver20/ptz/wsdl";
const SCHEMA: &str = "http://www.onvif.org/ver10/schema";

/// XML text and attribute escaping.
pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c => o.push(c),
        }
    }
    o
}

/// The WS-Security header: `nonce` 16 random bytes, `created` the UTC time
/// (`2026-12-12T10:00:00Z`; cameras refuse a digest made too far from their clock).
pub fn security(user: &str, password: &[u8], nonce: &[u8; 16], created: &str) -> String {
    security_with(user, password, nonce, created, "")
}

/// [`security`] with more header elements (WS-Addressing for events, see [`addressing`]).
pub fn security_with(user: &str, password: &[u8], nonce: &[u8; 16], created: &str, extra: &str) -> String {
    let digest = sha1::digest(&[nonce, created.as_bytes(), password]);
    let d = base64::encode(&digest);
    let n = base64::encode(nonce);
    format!(
        concat!(
            r#"<s:Header><Security s:mustUnderstand="1" xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">"#,
            r#"<UsernameToken><Username>{}</Username>"#,
            r#"<Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{}</Password>"#,
            r#"<Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">{}</Nonce>"#,
            r#"<Created xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{}</Created>"#,
            r#"</UsernameToken></Security>{}</s:Header>"#
        ),
        escape(user),
        core::str::from_utf8(&d).unwrap_or(""),
        core::str::from_utf8(&n).unwrap_or(""),
        escape(created),
        extra
    )
}

/// WS-Addressing `Action` and `To` (event subscriptions want them).
pub fn addressing(action: &str, to: &str) -> String {
    format!(
        r#"<a:Action xmlns:a="http://www.w3.org/2005/08/addressing">{}</a:Action><a:To xmlns:a="http://www.w3.org/2005/08/addressing">{}</a:To>"#,
        escape(action),
        escape(to)
    )
}

pub const EVENTS: &str = "http://www.onvif.org/ver10/events/wsdl";
pub const PULL_ACTION: &str = "http://www.onvif.org/ver10/events/wsdl/PullPointSubscription/PullMessagesRequest";
pub const CREATE_ACTION: &str = "http://www.onvif.org/ver10/events/wsdl/EventPortType/CreatePullPointSubscriptionRequest";

pub fn envelope(header: &str, body: &str) -> String {
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">{header}<s:Body>{body}</s:Body></s:Envelope>"#)
}

/// The requests' bodies.
pub mod body {
    use super::*;

    pub fn get_profiles() -> String {
        format!(r#"<GetProfiles xmlns="{MEDIA}"/>"#)
    }

    pub fn get_presets(profile: &str) -> String {
        format!(r#"<GetPresets xmlns="{PTZ}"><ProfileToken>{}</ProfileToken></GetPresets>"#, escape(profile))
    }

    /// Pan/tilt at velocity `(x, y)`, each -1..=1 (right and up positive), for at most
    /// `timeout_s` seconds (a lost Stop cannot leave the camera turning).
    pub fn continuous_move(profile: &str, x: f32, y: f32, timeout_s: u32) -> String {
        let c = |v: f32| v.clamp(-1.0, 1.0);
        format!(
            r#"<ContinuousMove xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><Velocity><PanTilt xmlns="{SCHEMA}" x="{:.2}" y="{:.2}"/></Velocity><Timeout>PT{}S</Timeout></ContinuousMove>"#,
            escape(profile),
            c(x),
            c(y),
            timeout_s
        )
    }

    pub fn stop(profile: &str) -> String {
        format!(r#"<Stop xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><PanTilt>true</PanTilt><Zoom>true</Zoom></Stop>"#, escape(profile))
    }

    /// Saves the current position as a new preset named `name`; the answer holds its token.
    pub fn set_preset(profile: &str, name: &str) -> String {
        format!(
            r#"<SetPreset xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><PresetName>{}</PresetName></SetPreset>"#,
            escape(profile),
            escape(name)
        )
    }

    pub fn remove_preset(profile: &str, preset: &str) -> String {
        format!(
            r#"<RemovePreset xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><PresetToken>{}</PresetToken></RemovePreset>"#,
            escape(profile),
            escape(preset)
        )
    }

    /// Pan/tilt by `(x, y)` in the camera's generic translation space (-1..=1 each way).
    pub fn relative_move(profile: &str, x: f32, y: f32) -> String {
        let c = |v: f32| v.clamp(-1.0, 1.0);
        format!(
            r#"<RelativeMove xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><Translation><PanTilt xmlns="{SCHEMA}" x="{:.3}" y="{:.3}"/></Translation></RelativeMove>"#,
            escape(profile),
            c(x),
            c(y)
        )
    }

    /// A pull-point subscription to the camera's events, kept `minutes` minutes unless
    /// renewed.
    pub fn create_pull_point(minutes: u32) -> String {
        format!(r#"<CreatePullPointSubscription xmlns="{EVENTS}"><InitialTerminationTime>PT{minutes}M</InitialTerminationTime></CreatePullPointSubscription>"#)
    }

    /// Waits up to `seconds` for events (at most `limit` of them).
    pub fn pull_messages(seconds: u32, limit: u32) -> String {
        format!(r#"<PullMessages xmlns="{EVENTS}"><Timeout>PT{seconds}S</Timeout><MessageLimit>{limit}</MessageLimit></PullMessages>"#)
    }

    pub fn goto_preset(profile: &str, preset: &str) -> String {
        format!(
            r#"<GotoPreset xmlns="{PTZ}"><ProfileToken>{}</ProfileToken><PresetToken>{}</PresetToken></GotoPreset>"#,
            escape(profile),
            escape(preset)
        )
    }
}

/// An HTTP/1.1 POST of `soap` to `host:port` [`PATH`] (the connection closes after it).
pub fn http_post(host: &str, port: u16, soap: &str) -> Vec<u8> {
    http_post_to(host, port, PATH, soap)
}

/// [`http_post`] to another path (an event subscription's address).
pub fn http_post_to(host: &str, port: u16, path: &str, soap: &str) -> Vec<u8> {
    format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/soap+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{soap}",
        soap.len()
    )
    .into_bytes()
}

/// `http://host[:port]/path` split (host, port, path); only plain http.
pub fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let (hp, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hp.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (hp, 80),
    };
    let ok = !host.is_empty() && host.len() <= 64 && host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-');
    (ok && path.len() <= 256 && path.bytes().all(|c| c.is_ascii_graphic())).then(|| (host.to_string(), port, path.to_string()))
}

/// The address of a new pull-point subscription (CreatePullPointSubscription's answer).
pub fn subscription_address(xml: &str) -> Option<String> {
    let (_, r) = elements(xml, "SubscriptionReference").into_iter().next()?;
    let (_, a) = elements(r, "Address").into_iter().next()?;
    let a = a.trim();
    (a.len() <= 256).then(|| a.to_string())
}

/// Motion in pulled events: `Some(true)` motion began, `Some(false)` it ended, `None` no
/// motion event (the last one wins). Cameras name it `IsMotion` (cell motion detector) or
/// `State` under a motion topic.
pub fn motion(xml: &str) -> Option<bool> {
    let mut last = None;
    for (_, msg) in elements(xml, "NotificationMessage") {
        let topic = elements(msg, "Topic").first().map(|(_, t)| *t).unwrap_or("");
        let motion_topic = topic.contains("Motion") || topic.contains("motion");
        for (attrs, _) in elements(msg, "SimpleItem") {
            let name = attr(attrs, "Name").unwrap_or_default();
            if (name == "IsMotion" || (motion_topic && name == "State"))
                && let Some(v) = attr(attrs, "Value")
            {
                last = Some(v == "true" || v == "1");
            }
        }
    }
    last
}

/// Status and body of a complete HTTP response (`None` while incomplete or unreadable).
/// `closed`: the server closed the connection (a body without a length ends there).
pub fn http_response(b: &[u8], closed: bool) -> Option<(u16, &[u8])> {
    let end = b.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = core::str::from_utf8(&b[..end]).ok()?;
    let status = head.strip_prefix("HTTP/1.")?.get(2..5)?.parse().ok()?;
    let body = &b[end + 4..];
    let len = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
    });
    match len {
        Some(n) if body.len() >= n => Some((status, &body[..n])),
        Some(_) => None,
        None if closed => Some((status, body)),
        None => None,
    }
}

/// Elements whose local name is `name` (any prefix): their attributes text and content.
fn elements<'a>(xml: &'a str, name: &str) -> Vec<(&'a str, &'a str)> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        let qname = tag.split_whitespace().next().unwrap_or("");
        let local = qname.rsplit(':').next().unwrap_or("");
        if !qname.starts_with('/') && local == name {
            let attrs = &tag[qname.len()..];
            let selfclosing = tag.ends_with('/');
            let after = &rest[end + 1..];
            let content = if selfclosing {
                ""
            } else {
                let close = format!("</{qname}>");
                after.find(&close).map_or("", |c| &after[..c])
            };
            out.push((attrs.trim_end_matches('/'), content));
            if out.len() >= 64 {
                break;
            }
        }
        rest = &rest[end + 1..];
    }
    out
}

/// The value of attribute `name` (bounded, printable ASCII only).
fn attr(attrs: &str, name: &str) -> Option<String> {
    let k = format!("{name}=\"");
    let i = attrs.find(&k)? + k.len();
    let v = &attrs[i..i + attrs[i..].find('"')?];
    (v.len() <= 64 && v.bytes().all(|c| c.is_ascii_graphic() || c == b' ')).then(|| v.to_string())
}

fn text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(64).collect::<String>().trim().to_string()
}

/// The media profiles' tokens (GetProfiles), those with a PTZ configuration first.
pub fn profiles(xml: &str) -> Vec<String> {
    let mut with = Vec::new();
    let mut without = Vec::new();
    for (attrs, content) in elements(xml, "Profiles") {
        if let Some(t) = attr(attrs, "token") {
            if content.contains("PTZConfiguration") { with.push(t) } else { without.push(t) }
        }
    }
    with.extend(without);
    with
}

/// A saved position: its token and name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preset {
    pub token: String,
    pub name: String,
}

/// The presets (GetPresets).
pub fn presets(xml: &str) -> Vec<Preset> {
    elements(xml, "Preset")
        .into_iter()
        .filter_map(|(attrs, content)| {
            let token = attr(attrs, "token")?;
            let name = elements(content, "Name").first().map(|(_, n)| text(n)).filter(|n| !n.is_empty()).unwrap_or_else(|| token.clone());
            Some(Preset { token, name })
        })
        .collect()
}

/// A SOAP fault's reason (or its subcode), for messages.
pub fn fault(xml: &str) -> Option<String> {
    elements(xml, "Fault").first()?;
    let reason = elements(xml, "Text").first().map(|(_, t)| text(t)).filter(|t| !t.is_empty());
    reason.or_else(|| elements(xml, "Value").last().map(|(_, v)| text(v))).or_else(|| Some(String::from("fault")))
}
