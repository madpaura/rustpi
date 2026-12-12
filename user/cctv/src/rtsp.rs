//! RTSP 1.0 (RFC 2326) as a client playing one video track over the TCP connection itself
//! (interleaved RTP, `$` frames): reading what the server sends ([`read`]) and the steps
//! DESCRIBE, SETUP, PLAY with login and keep-alives ([`Client`]). No I/O here: the app writes
//! the bytes [`Client`] gives and feeds back what it reads.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::auth::{self, Challenge, Credentials};
use crate::sdp::{self, Media, Sdp};

/// Headers and body of a response are refused past these (a confused or hostile server).
const HEAD_MAX: usize = 16 * 1024;
const BODY_MAX: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// The first header named `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn cseq(&self) -> Option<u32> {
        self.header("CSeq")?.trim().parse().ok()
    }
}

/// One thing read from the connection.
#[derive(Debug, PartialEq, Eq)]
pub enum Item<'a> {
    /// Not enough bytes yet.
    More,
    /// A response, and the bytes it took.
    Response(Response, usize),
    /// An interleaved frame: channel, payload, bytes taken.
    Frame(u8, &'a [u8], usize),
    /// Bytes to drop: a request from the server (answered by nothing) or noise.
    Skip(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    TooLarge,
    Malformed,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Reads the next item at the start of `buf`.
pub fn read(buf: &[u8]) -> Result<Item<'_>, ReadError> {
    if buf.is_empty() {
        return Ok(Item::More);
    }
    if buf[0] == b'$' {
        if buf.len() < 4 {
            return Ok(Item::More);
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if buf.len() < 4 + len {
            return Ok(Item::More);
        }
        return Ok(Item::Frame(buf[1], &buf[4..4 + len], 4 + len));
    }
    if !buf[0].is_ascii_alphabetic() {
        // Not the start of a message: resynchronise on the next `$` or `RTSP/`.
        let next = (1..buf.len()).find(|&i| buf[i] == b'$' || buf[i..].starts_with(b"RTSP/")).unwrap_or(buf.len());
        return Ok(Item::Skip(next));
    }
    let Some(end) = find(buf, b"\r\n\r\n") else {
        return if buf.len() > HEAD_MAX { Err(ReadError::TooLarge) } else { Ok(Item::More) };
    };
    if end > HEAD_MAX {
        return Err(ReadError::TooLarge);
    }
    let head = core::str::from_utf8(&buf[..end]).map_err(|_| ReadError::Malformed)?;
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((String::from(k.trim()), String::from(v.trim())));
        }
    }
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        .map(|(_, v)| v.parse().map_err(|_| ReadError::Malformed))
        .transpose()?
        .unwrap_or(0);
    if len > BODY_MAX {
        return Err(ReadError::TooLarge);
    }
    let total = end + 4 + len;
    if buf.len() < total {
        return Ok(Item::More);
    }
    let Some(rest) = first.strip_prefix("RTSP/1.0 ") else {
        return Ok(Item::Skip(total)); // a request from the server
    };
    let status = rest.get(..3).and_then(|s| s.parse().ok()).ok_or(ReadError::Malformed)?;
    Ok(Item::Response(Response { status, headers, body: buf[end + 4..total].to_vec() }, total))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The server refused the login.
    Unauthorized,
    /// Another failure status.
    Status(u16),
    /// No H.264 video in the description.
    NoVideo,
    Protocol(&'static str),
}

/// What the app does after a response.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Write these bytes.
    Send(Vec<u8>),
    /// Frames follow (RTP on channel 0, RTCP on 1).
    Playing,
    /// Nothing to do (a keep-alive's answer).
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Describe,
    Setup,
    /// The sound track (when asked for and offered in G.711).
    SetupAudio,
    Play,
    Playing,
}

/// One RTSP session playing a stream's video.
pub struct Client {
    url: String,
    cred: Credentials,
    cnonce: String,
    user_agent: &'static str,
    cseq: u32,
    /// The CSeq of the request in flight for `step` (keep-alives have others).
    pending: u32,
    step: Step,
    challenge: Option<Challenge>,
    nc: u32,
    /// A refused login is retried once with a fresh challenge (a stale nonce), then reported.
    retried: bool,
    session: Option<String>,
    timeout_s: u32,
    sdp: Option<Sdp>,
    base: String,
    video: Option<Media>,
    /// Set up the sound track too (channels 2 and 3).
    want_audio: bool,
    audio: Option<Media>,
    /// The camera's answer to the sound track's SETUP (its `Transport`), for the log.
    pub audio_transport: Option<String>,
}

impl Client {
    /// `url`: `rtsp://host[:port]/path` (no credentials in it); `cnonce`: random hex for
    /// Digest's `qop=auth`.
    pub fn new(url: &str, cred: Credentials, cnonce: &str) -> Client {
        Client {
            url: String::from(url),
            cred,
            cnonce: String::from(cnonce),
            user_agent: "vibeOS-cctv",
            cseq: 0,
            pending: 0,
            step: Step::Describe,
            challenge: None,
            nc: 0,
            retried: false,
            session: None,
            timeout_s: 60,
            sdp: None,
            base: String::from(url),
            video: None,
            want_audio: false,
            audio: None,
            audio_transport: None,
        }
    }

    /// Also plays the sound track, if the stream has one in G.711 (A-law or µ-law): RTP on
    /// channel 2.
    pub fn with_audio(mut self) -> Client {
        self.want_audio = true;
        self
    }

    /// The sound track being played.
    pub fn audio(&self) -> Option<&Media> {
        self.audio.as_ref()
    }

    /// The first request.
    pub fn start(&mut self) -> Vec<u8> {
        self.step = Step::Describe;
        let url = self.url.clone();
        self.request("DESCRIBE", &url, &[("Accept", "application/sdp")])
    }

    /// The session description (after DESCRIBE).
    pub fn sdp(&self) -> Option<&Sdp> {
        self.sdp.as_ref()
    }

    /// The video track being played.
    pub fn video(&self) -> Option<&Media> {
        self.video.as_ref()
    }

    /// Seconds after which the server forgets an idle session: keep-alives go at half that.
    pub fn timeout_s(&self) -> u32 {
        self.timeout_s
    }

    pub fn playing(&self) -> bool {
        self.step == Step::Playing
    }

    /// A keep-alive (GET_PARAMETER, which servers answer without side effects).
    pub fn keepalive(&mut self) -> Vec<u8> {
        let url = self.url.clone();
        self.request("GET_PARAMETER", &url, &[])
    }

    /// Ends the session (best effort: the connection closes anyway).
    pub fn teardown(&mut self) -> Vec<u8> {
        let url = self.url.clone();
        self.request("TEARDOWN", &url, &[])
    }

    fn request(&mut self, method: &str, uri: &str, extra: &[(&str, &str)]) -> Vec<u8> {
        self.cseq += 1;
        let mut s = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {}\r\n", self.cseq, self.user_agent);
        if let Some(c) = &self.challenge {
            self.nc += 1;
            s.push_str("Authorization: ");
            s.push_str(&auth::answer(c, &self.cred, method, uri, self.nc, &self.cnonce));
            s.push_str("\r\n");
        }
        if let Some(id) = &self.session {
            s.push_str(&format!("Session: {id}\r\n"));
        }
        for (k, v) in extra {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        s.push_str("\r\n");
        if !matches!(method, "GET_PARAMETER" | "TEARDOWN") {
            self.pending = self.cseq;
        }
        s.into_bytes()
    }

    /// The request for the current step again (after a new login challenge).
    fn repeat(&mut self) -> Vec<u8> {
        match self.step {
            Step::Describe => self.start(),
            Step::Setup => self.setup(),
            Step::SetupAudio => self.setup_audio(),
            Step::Play | Step::Playing => self.play(),
        }
    }

    fn setup(&mut self) -> Vec<u8> {
        let uri = self.video.as_ref().map(|m| sdp::resolve(&self.base, &m.control)).unwrap_or_else(|| self.url.clone());
        self.request("SETUP", &uri, &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")])
    }

    fn setup_audio(&mut self) -> Vec<u8> {
        let uri = self.audio.as_ref().map(|m| sdp::resolve(&self.base, &m.control)).unwrap_or_else(|| self.url.clone());
        self.request("SETUP", &uri, &[("Transport", "RTP/AVP/TCP;unicast;interleaved=2-3")])
    }

    fn play(&mut self) -> Vec<u8> {
        let uri = self.sdp.as_ref().and_then(|s| s.control.as_ref()).map(|c| sdp::resolve(&self.base, c)).unwrap_or_else(|| self.base.clone());
        self.request("PLAY", &uri, &[("Range", "npt=0.000-")])
    }

    /// Handles a response from the server.
    pub fn on_response(&mut self, r: &Response) -> Result<Event, Error> {
        if r.cseq() != Some(self.pending) {
            return Ok(Event::Nothing); // a keep-alive's, or an old one
        }
        if r.status == 401 {
            let challenges: Vec<Challenge> = r.headers_named("WWW-Authenticate").filter_map(auth::parse_challenge).collect();
            let Some(c) = auth::choose(&challenges).cloned() else {
                return Err(Error::Unauthorized);
            };
            if self.challenge.is_some() {
                if self.retried {
                    return Err(Error::Unauthorized);
                }
                self.retried = true;
            }
            self.challenge = Some(c);
            self.nc = 0;
            return Ok(Event::Send(self.repeat()));
        }
        if !(200..300).contains(&r.status) {
            return Err(Error::Status(r.status));
        }
        self.retried = false;
        match self.step {
            Step::Describe => {
                let text = core::str::from_utf8(&r.body).map_err(|_| Error::Protocol("description is not text"))?;
                let sdp = sdp::parse(text);
                if let Some(b) = r.header("Content-Base").or_else(|| r.header("Content-Location")) {
                    self.base = String::from(b);
                }
                self.video = sdp.media.iter().find(|m| m.kind == "video" && m.encoding.eq_ignore_ascii_case("H264")).cloned();
                if self.want_audio {
                    self.audio = sdp
                        .media
                        .iter()
                        .find(|m| m.kind == "audio" && (m.encoding.eq_ignore_ascii_case("PCMA") || m.encoding.eq_ignore_ascii_case("PCMU")))
                        .cloned();
                }
                self.sdp = Some(sdp);
                if self.video.is_none() {
                    return Err(Error::NoVideo);
                }
                self.step = Step::Setup;
                Ok(Event::Send(self.setup()))
            }
            Step::Setup => {
                let s = r.header("Session").ok_or(Error::Protocol("no session"))?;
                let mut parts = s.split(';');
                self.session = Some(String::from(parts.next().unwrap_or("").trim()));
                for p in parts {
                    if let Some(t) = p.trim().strip_prefix("timeout=") {
                        self.timeout_s = t.trim().parse().unwrap_or(60).clamp(10, 600);
                    }
                }
                if let Some(t) = r.header("Transport")
                    && !t.contains("interleaved=0")
                {
                    return Err(Error::Protocol("the server chose other channels"));
                }
                if self.audio.is_some() {
                    self.step = Step::SetupAudio;
                    return Ok(Event::Send(self.setup_audio()));
                }
                self.step = Step::Play;
                Ok(Event::Send(self.play()))
            }
            Step::SetupAudio => {
                self.audio_transport = Some(String::from(r.header("Transport").unwrap_or("(none)")));
                // Refused channels: play without sound rather than fail.
                if r.header("Transport").is_some_and(|t| !t.contains("interleaved=2")) {
                    self.audio = None;
                }
                self.step = Step::Play;
                Ok(Event::Send(self.play()))
            }
            Step::Play => {
                self.step = Step::Playing;
                Ok(Event::Playing)
            }
            Step::Playing => Ok(Event::Nothing),
        }
    }
}
