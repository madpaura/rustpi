//! The camera list, `/data/etc/cctv.conf`: one `[camera N]` section each, with its name,
//! address, RTSP port, user and stream paths. Passwords are not here: each camera's is the
//! secret store's record [`secret_name`].
//!
//! ```text
//! [camera 1]
//! name = Porch
//! host = 192.168.1.20
//! port = 554
//! user = viewer
//! main = stream1
//! sub = stream2
//! ```

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const PATH: &str = "/data/etc/cctv.conf";
/// More are refused (a tile each).
pub const MAX_CAMERAS: usize = 9;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Camera {
    /// Stable number (names its secret).
    pub id: u32,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Path of the full-quality stream (`stream1` on TP-Link Tapo cameras).
    pub main: String,
    /// Path of the low-resolution stream for tiles (`stream2`).
    pub sub: String,
}

impl Camera {
    pub fn new(id: u32) -> Camera {
        Camera {
            id,
            name: format!("Camera {id}"),
            host: String::new(),
            port: 554,
            user: String::new(),
            main: String::from("stream1"),
            sub: String::from("stream2"),
        }
    }

    /// `rtsp://host:port/path` of the full stream (`main`) or the tile's.
    pub fn url(&self, main: bool) -> String {
        let path = if main { &self.main } else { &self.sub };
        format!("rtsp://{}:{}/{}", self.host, self.port, path.trim_start_matches('/'))
    }
}

/// The secret store's record for camera `id`'s password.
pub fn secret_name(id: u32) -> String {
    format!("cctv-{id}")
}

/// A host name or IPv4 address as typed: letters, digits, dots and dashes only.
pub fn valid_host(h: &str) -> bool {
    !h.is_empty() && h.len() <= 64 && h.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

fn valid_path(p: &str) -> bool {
    !p.is_empty() && p.len() <= 128 && p.bytes().all(|c| c.is_ascii_graphic() && c != b'#')
}

/// One line's problem, for the app to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub line: usize,
    pub what: &'static str,
}

/// Reads the file; bad lines are reported and skipped, cameras without a valid host dropped.
pub fn parse(text: &str) -> (Vec<Camera>, Vec<Problem>) {
    let mut cams: Vec<Camera> = Vec::new();
    let mut problems = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let line_no = n + 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(h) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            match h.trim().strip_prefix("camera").map(|i| i.trim().parse::<u32>()) {
                Some(Ok(id)) if id > 0 && id < 1000 && !cams.iter().any(|c| c.id == id) => cams.push(Camera::new(id)),
                _ => problems.push(Problem { line: line_no, what: "bad or repeated section" }),
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            problems.push(Problem { line: line_no, what: "not key = value" });
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        let Some(c) = cams.last_mut() else {
            problems.push(Problem { line: line_no, what: "outside a [camera N] section" });
            continue;
        };
        let ok = match k {
            "name" if !v.is_empty() && v.len() <= 64 && !v.chars().any(char::is_control) => {
                c.name = v.to_string();
                true
            }
            "host" if valid_host(v) => {
                c.host = v.to_string();
                true
            }
            "port" => v.parse::<u16>().ok().filter(|&p| p > 0).map(|p| c.port = p).is_some(),
            "user" if v.len() <= 64 && !v.chars().any(|ch| ch.is_control() || ch == '"' || ch == ':') => {
                c.user = v.to_string();
                true
            }
            "main" if valid_path(v) => {
                c.main = v.to_string();
                true
            }
            "sub" if valid_path(v) => {
                c.sub = v.to_string();
                true
            }
            _ => false,
        };
        if !ok {
            problems.push(Problem { line: line_no, what: "unknown key or bad value" });
        }
    }
    cams.retain(|c| !c.host.is_empty());
    cams.truncate(MAX_CAMERAS);
    (cams, problems)
}

/// Writes the list back.
pub fn write(cams: &[Camera]) -> String {
    let mut s = String::from("# Cameras for the CCTV app (passwords are in the secret store).\n");
    for c in cams {
        s.push_str(&format!(
            "\n[camera {}]\nname = {}\nhost = {}\nport = {}\nuser = {}\nmain = {}\nsub = {}\n",
            c.id, c.name, c.host, c.port, c.user, c.main, c.sub
        ));
    }
    s
}

/// The lowest free id.
pub fn next_id(cams: &[Camera]) -> u32 {
    (1..).find(|i| !cams.iter().any(|c| c.id == *i)).unwrap_or(1)
}
