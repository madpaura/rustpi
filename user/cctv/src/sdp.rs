//! Session descriptions (RFC 4566) as RTSP servers send them: the media, their payload format
//! and control URLs, H.264's parameter sets (RFC 6184 `sprop-parameter-sets`).

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Media {
    /// `video`, `audio`...
    pub kind: String,
    pub payload: u8,
    /// `H264`, `PCMA`... (from `a=rtpmap`).
    pub encoding: String,
    pub clock_rate: u32,
    /// `a=control` (relative to the base URL, or absolute).
    pub control: String,
    /// `a=fmtp` parameters.
    pub fmtp: Vec<(String, String)>,
}

impl Media {
    pub fn fmtp(&self, key: &str) -> Option<&str> {
        self.fmtp.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// H.264's SPS and PPS from `sprop-parameter-sets` (NAL units without start codes).
    pub fn parameter_sets(&self) -> Vec<Vec<u8>> {
        self.fmtp("sprop-parameter-sets")
            .map(|v| v.split(',').filter_map(|p| crate::base64::decode(p.trim().as_bytes())).filter(|n| !n.is_empty()).collect())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sdp {
    /// Session-level `a=control` (the aggregate URL for PLAY).
    pub control: Option<String>,
    pub media: Vec<Media>,
}

/// Reads a description; unknown lines are ignored.
pub fn parse(text: &str) -> Sdp {
    let mut sdp = Sdp::default();
    for line in text.lines() {
        let line = line.trim_end();
        if let Some(m) = line.strip_prefix("m=") {
            let mut f = m.split_whitespace();
            let kind = String::from(f.next().unwrap_or(""));
            let payload = f.nth(2).and_then(|p| p.parse().ok()).unwrap_or(0);
            sdp.media.push(Media { kind, payload, ..Media::default() });
        } else if let Some(a) = line.strip_prefix("a=") {
            let (name, value) = a.split_once(':').unwrap_or((a, ""));
            match (name, sdp.media.last_mut()) {
                ("control", None) => sdp.control = Some(String::from(value.trim())),
                ("control", Some(m)) => m.control = String::from(value.trim()),
                ("rtpmap", Some(m)) => {
                    let (pt, rest) = value.split_once(' ').unwrap_or((value, ""));
                    if pt.trim().parse::<u8>().ok() == Some(m.payload) {
                        let mut f = rest.trim().split('/');
                        m.encoding = String::from(f.next().unwrap_or(""));
                        m.clock_rate = f.next().and_then(|r| r.parse().ok()).unwrap_or(0);
                    }
                }
                ("fmtp", Some(m)) => {
                    let (pt, rest) = value.split_once(' ').unwrap_or((value, ""));
                    if pt.trim().parse::<u8>().ok() == Some(m.payload) {
                        for kv in rest.split(';') {
                            if let Some((k, v)) = kv.split_once('=') {
                                m.fmtp.push((String::from(k.trim()), String::from(v.trim())));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    sdp
}

/// A control URL against the base: absolute ones as they are, `*` the base itself.
pub fn resolve(base: &str, control: &str) -> String {
    if control.is_empty() || control == "*" {
        return String::from(base);
    }
    if control.len() >= 7 && control[..7].eq_ignore_ascii_case("rtsp://") {
        return String::from(control);
    }
    let mut s = String::from(base);
    if !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(control.trim_start_matches('/'));
    s
}
