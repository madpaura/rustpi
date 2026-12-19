//! One client: the socket, TLS once negotiated, the RDP session, the login and then the
//! desktop. Non-blocking throughout: `step` moves what can move and returns; the main loop
//! waits on the socket (and on writability while output is queued).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_proto::mirror::{Ev, ToDesktop};
use vibe_rdp::clip::{Clip, Out};
use vibe_rdp::rdpdr::{self, Rdpdr};
use vibe_rdp::sound::{self, Format, Sound};
use vibe_rdp::input::Input;
use vibe_rdp::update::{Dirty, Frame, Rect};
use vibe_rdp::{Event, Session};
use vibe_rt::Error;
use vibe_rt::channel::Channel;
use vibe_rt::handle::AsHandle;
use vibe_rt::net::TcpStream;
use vibe_rt::println;
use vibe_rt::random::OsRng;
use vibe_rt::sys;
use vibe_rt::time::{Duration, Instant};
use vibe_tls::{Server, ServerConfig};

use crate::login::{Key, Login};

/// A client has this long to log in.
const LOGIN_TIME: Duration = Duration::from_secs(120);
/// Wrong passwords before the connection is closed.
const MAX_ATTEMPTS: u32 = 5;
/// Output queued before new screen updates wait (they are merged meanwhile).
const BACKLOG: usize = 512 * 1024;

#[derive(PartialEq, Eq)]
enum Mode {
    /// Connecting or logging in.
    Login,
    /// Logged in: the desktop.
    Desktop,
}

pub struct Conn {
    sock: TcpStream,
    peer: String,
    tls: Option<Server>,
    tls_config: Arc<ServerConfig>,
    session: Session,
    /// Bytes before TLS (one PDU at a time goes to the session).
    pre: Vec<u8>,
    /// Session output not yet taken by TLS.
    plain: Vec<u8>,
    /// Encrypted (or pre-TLS) bytes not yet sent.
    wire: Vec<u8>,
    mode: Mode,
    login: Option<Login>,
    attempts: u32,
    /// The password the client sent with its request (checked once the session is up).
    offered: Option<String>,
    password: Option<String>,
    deadline: Option<Instant>,
    clip: Clip,
    /// Sound to the client (`rdpsnd`), started once device redirection (`rdpdr`) is up.
    sound: Sound,
    rdpdr: Rdpdr,
    sound_started: bool,
    /// Our clock for the sound PDUs' timestamps.
    t0: Instant,
    /// Damage waiting for the output to drain, merged on the tile grid: a dragged window's
    /// frames pile up there as one area each, never as a growing list encoded again and again.
    dirty: Dirty,
    /// A screen-to-screen copy waiting for the flush: it goes with the bitmaps of what it
    /// uncovered, in one PDU (destination, source).
    copy: Option<(Rect, u32, u32)>,
    pub dead: bool,
    /// What the main loop must tell the compositor.
    pub to_desktop: Vec<ToDesktop>,
}

impl Conn {
    pub fn new(
        sock: TcpStream,
        peer: String,
        tls_config: Arc<ServerConfig>,
        width: u32,
        height: u32,
        password: Option<String>,
    ) -> Conn {
        println!("rdpd: connection from {}", peer);
        Conn {
            sock,
            peer,
            tls: None,
            tls_config,
            session: Session::new(width as u16, height as u16),
            pre: Vec::new(),
            plain: Vec::new(),
            wire: Vec::new(),
            mode: Mode::Login,
            login: None,
            attempts: 0,
            offered: None,
            password,
            deadline: Some(Instant::after(LOGIN_TIME)),
            clip: Clip::new(),
            sound: Sound::new(),
            rdpdr: Rdpdr::new(),
            sound_started: false,
            t0: Instant::now(),
            dirty: Dirty::new(width, height),
            copy: None,
            dead: false,
            to_desktop: Vec::new(),
        }
    }

    pub fn socket(&self) -> &TcpStream {
        &self.sock
    }

    /// Output is waiting (to be encrypted or sent): the loop waits for the socket to take
    /// more, not only for the client to send something.
    pub fn wants_write(&self) -> bool {
        !self.wire.is_empty()
            || !self.plain.is_empty()
            || self.tls.as_ref().is_some_and(|t| !t.output().is_empty())
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }


    fn end(&mut self, why: &str) {
        if !self.dead {
            println!("rdpd: {}: {}", self.peer, why);
            if self.mode == Mode::Desktop {
                self.to_desktop.push(ToDesktop::Watch(false));
            }
            self.dead = true;
        }
    }

    /// Moves bytes and handles events; call after any wake-up. Input goes to the desktop
    /// (`desk`) as soon as it is read, before any screen update is encoded: held behind an
    /// encode, a drag's pointer moves reached the desktop in bunches and the window jumped.
    pub fn step(&mut self, frame: Option<&Frame<'_>>, desk: &Channel) {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return self.end("did not log in in time");
        }
        for _ in 0..32 {
            if self.dead {
                return;
            }
            let moved = self.read();
            self.events(frame);
            for m in self.to_desktop.drain(..) {
                let _ = desk.write(&m.encode(), &mut Vec::new());
            }
            self.flush_damage(frame);
            let sent = self.write();
            if !moved && !sent {
                break;
            }
        }
    }

    /// Socket in, through TLS when it runs. Whether anything came.
    fn read(&mut self) -> bool {
        let mut buf = [0u8; 16 * 1024];
        let n = match self.sock.try_read(&mut buf) {
            Ok(0) => {
                self.end("closed by the client");
                return false;
            }
            Ok(n) => n,
            Err(Error::SHOULD_WAIT) => return false,
            Err(_) => {
                self.end("connection lost");
                return false;
            }
        };
        let data = &buf[..n];
        match self.tls.as_mut() {
            None => {
                self.pre.extend_from_slice(data);
                self.feed_pre();
            }
            Some(_) => {
                let mut at = 0;
                while at < data.len() && !self.dead {
                    let Some(t) = self.tls.as_mut() else { break };
                    let space = t.input_space();
                    let k = space.len().min(data.len() - at);
                    if k == 0 {
                        break;
                    }
                    space[..k].copy_from_slice(&data[at..at + k]);
                    let ok = t.input_filled(k).is_ok();
                    if !ok {
                        self.end("TLS failed");
                        return false;
                    }
                    at += k;
                    self.drain_tls();
                }
            }
        }
        true
    }

    /// Before TLS: whole PDUs to the session, one at a time (what follows the X.224 request
    /// belongs to TLS).
    fn feed_pre(&mut self) {
        while self.tls.is_none()
            && let Some(n) = vibe_rdp::wire::pdu_length(&self.pre)
            && self.pre.len() >= n
            && n > 0
        {
            let pdu: Vec<u8> = self.pre.drain(..n).collect();
            if self.session.input(&pdu).is_err() {
                return self.end("bad connection request");
            }
            self.events(None);
        }
    }

    /// Decrypted application data to the session.
    fn drain_tls(&mut self) {
        let Some(t) = self.tls.as_mut() else { return };
        let mut buf = [0u8; 16 * 1024];
        loop {
            match t.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if self.session.input(&buf[..n]).is_err() {
                        return self.end("protocol error");
                    }
                }
                Err(_) => return self.end("TLS failed"),
            }
        }
    }

    /// Session output through TLS (or in the clear before it) onto the socket. Whether
    /// anything was sent.
    fn write(&mut self) -> bool {
        let out = self.session.output();
        match self.tls.as_mut() {
            None => self.wire.extend_from_slice(&out),
            Some(t) => {
                self.plain.extend_from_slice(&out);
                while !self.plain.is_empty() {
                    match t.write(&self.plain) {
                        Ok(0) => break,
                        Ok(n) => {
                            self.plain.drain(..n);
                        }
                        Err(_) => {
                            self.end("TLS failed");
                            return false;
                        }
                    }
                }
                let o = t.output();
                if !o.is_empty() {
                    self.wire.extend_from_slice(o);
                    let n = o.len();
                    t.consume_output(n);
                }
            }
        }
        if self.wire.is_empty() {
            return false;
        }
        match sys::socket_send(self.sock.raw(), &self.wire, 0) {
            Ok(n) => {
                self.wire.drain(..n);
                n > 0
            }
            Err(Error::SHOULD_WAIT) => false,
            Err(_) => {
                self.end("connection lost");
                false
            }
        }
    }

    fn backlog(&self) -> usize {
        self.plain.len() + self.wire.len()
    }

    fn events(&mut self, frame: Option<&Frame<'_>>) {
        while let Some(e) = self.session.next_event() {
            match e {
                Event::StartTls => {
                    // The confirm goes out in the clear first.
                    let cc = self.session.output();
                    self.wire.extend_from_slice(&cc);
                    match Server::new(self.tls_config.clone(), &mut OsRng) {
                        Ok(t) => self.tls = Some(t),
                        Err(_) => return self.end("cannot start TLS"),
                    }
                    // Anything already received after the request is TLS.
                    let rest = core::mem::take(&mut self.pre);
                    if let Some(t) = self.tls.as_mut()
                        && !rest.is_empty()
                    {
                        let sp = t.input_space();
                        let k = sp.len().min(rest.len());
                        sp[..k].copy_from_slice(&rest[..k]);
                        let _ = t.input_filled(k);
                    }
                }
                Event::Login(info) => {
                    println!(
                        "rdpd: {}: client {:?} asks to log in as {:?}",
                        self.peer,
                        self.session.client().client_name,
                        info.user
                    );
                    if !info.password.is_empty() {
                        self.offered = Some(info.password);
                    }
                }
                Event::Ready => self.ready(frame),
                Event::Input(v) => self.input(&v),
                Event::Refresh(rects) => {
                    if self.mode == Mode::Desktop {
                        for r in rects {
                            self.dirty.add(r);
                        }
                    } else {
                        self.send_login();
                    }
                }
                Event::Visible(_) => {}
                Event::Channel { name, data } if self.mode == Mode::Desktop && name == rdpdr::NAME => {
                    match self.rdpdr.message(&data) {
                        Ok(out) => {
                            for m in out {
                                self.session.send_channel(rdpdr::NAME, &m);
                            }
                        }
                        Err(_) => println!("rdpd: {}: bad device redirection message", self.peer),
                    }
                    if self.rdpdr.is_ready() {
                        self.start_sound();
                    }
                }
                Event::Channel { name, data } if self.mode == Mode::Desktop && name == sound::NAME => {
                    let was = (self.sound.is_ready(), self.sound.is_mute());
                    match self.sound.message(&data, self.now_ms()) {
                        Ok(out) => {
                            for m in out {
                                self.session.send_channel(sound::NAME, &m);
                            }
                        }
                        Err(_) => println!("rdpd: {}: bad sound message", self.peer),
                    }
                    if was != (self.sound.is_ready(), self.sound.is_mute()) {
                        if self.sound.is_ready() {
                            println!("rdpd: {}: sound ready", self.peer);
                        } else if self.sound.is_mute() {
                            println!("rdpd: {}: the client plays no sound we send", self.peer);
                        }
                    }
                }
                Event::Channel { name, data } => {
                    if name == "cliprdr" && self.mode == Mode::Desktop {
                        let mut out = Vec::new();
                        let _ = self.clip.message(&data, &mut out);
                        for o in out {
                            match o {
                                Out::Send(m) => {
                                    self.session.send_channel("cliprdr", &m);
                                }
                                Out::Text(t) => self.to_desktop.push(ToDesktop::SetClipboard(t)),
                            }
                        }
                    }
                }
                Event::Closed(why) => return self.end(why),
            }
        }
    }

    /// The session is up: the desktop if the password came with the request, else the
    /// login screen.
    fn ready(&mut self, frame: Option<&Frame<'_>>) {
        let (w, h) = frame.map_or((1280, 800), |f| (f.width, f.height));
        let Some(stored) = self.password.clone() else {
            self.login = Some(Login::new(
                w,
                h,
                "No password is set: set one in Settings -> Remote Login",
            ));
            return self.send_login();
        };
        if let Some(p) = self.offered.take()
            && vibe_rdp::conf::verify(&stored, &p)
        {
            return self.logged_in();
        }
        self.login = Some(Login::new(w, h, ""));
        self.send_login();
    }

    fn logged_in(&mut self) {
        println!("rdpd: {}: logged in", self.peer);
        self.mode = Mode::Desktop;
        self.login = None;
        self.deadline = None;
        self.to_desktop.push(ToDesktop::Watch(true));
        for m in self.clip.start() {
            self.session.send_channel("cliprdr", &m);
        }
        // Sound: device redirection first when the client has it (Windows' client starts
        // its audio channel after it), else at once.
        if self.has_channel(rdpdr::NAME) {
            let m = self.rdpdr.start();
            self.session.send_channel(rdpdr::NAME, &m);
        } else {
            self.start_sound();
        }
    }

    fn has_channel(&self, name: &str) -> bool {
        self.session.client().channels.iter().any(|(n, _)| n == name)
    }

    fn start_sound(&mut self) {
        if !self.sound_started && self.has_channel(sound::NAME) {
            self.sound_started = true;
            let m = self.sound.start();
            self.session.send_channel(sound::NAME, &m);
        }
    }

    fn now_ms(&self) -> u32 {
        (Instant::now() - self.t0).as_millis() as u32
    }

    /// The client's format for a `rate` x `channels` stream, when its sound is ready.
    pub fn sound_format(&self, rate: u32, channels: u16) -> Option<(u16, Format)> {
        if self.dead || self.mode != Mode::Desktop || !self.sound.is_ready() {
            return None;
        }
        self.sound.choose(rate, channels)
    }

    /// Sends samples (little-endian, in the client's format number `format`), in PDUs of at
    /// most `sound::MAX_WAVE` bytes cut at frames. Dropped while the output is badly behind
    /// (the client then hears a gap, not a growing delay).
    pub fn play(&mut self, format: u16, frame_bytes: usize, pcm: &[u8]) {
        if !self.sound.is_ready() || self.backlog() > 4 * BACKLOG {
            return;
        }
        let chunk = sound::MAX_WAVE / frame_bytes * frame_bytes;
        let now = self.now_ms();
        for part in pcm.chunks(chunk) {
            if let Ok(ms) = self.sound.wave(format, part, now) {
                for m in ms {
                    self.session.send_channel(sound::NAME, &m);
                }
            }
        }
    }

    fn send_login(&mut self) {
        let Some(l) = self.login.as_ref() else { return };
        let f = Frame {
            px: &l.px,
            width: l.width,
            height: l.height,
            stride: l.width as usize,
        };
        let full = Rect {
            x: 0,
            y: 0,
            w: l.width,
            h: l.height,
        };
        self.session.send_bitmaps(&f, &[full]);
    }

    fn input(&mut self, v: &[Input]) {
        if self.mode == Mode::Desktop {
            let evs: Vec<Ev> = crate::keys::to_evdev(v);
            if !evs.is_empty() {
                self.to_desktop.push(ToDesktop::Input(evs));
            }
            return;
        }
        let Some(stored) = self.password.clone() else { return };
        for i in v {
            let Some(l) = self.login.as_mut() else { return };
            let k = match *i {
                Input::Key { code, pressed } => l.key(code, pressed),
                Input::Unicode { ch, pressed: true } => l.unicode(ch),
                _ => continue,
            };
            if let Key::Submit(p) = k {
                if vibe_rdp::conf::verify(&stored, &p) {
                    return self.logged_in();
                }
                self.attempts += 1;
                println!("rdpd: {}: wrong password ({} so far)", self.peer, self.attempts);
                if self.attempts >= MAX_ATTEMPTS {
                    return self.end("too many wrong passwords");
                }
                // A pause before the next try.
                vibe_rt::thread::sleep(Duration::from_secs(1));
                l.message = String::from("Wrong password, try again");
                l.draw();
            }
        }
        self.send_login();
    }

    /// Damage from the compositor (desktop mode).
    pub fn damage(&mut self, rects: &[(u16, u16, u16, u16)]) {
        if self.mode != Mode::Desktop {
            return;
        }
        for &(x, y, w, h) in rects {
            self.dirty.add(Rect {
                x: x as u32,
                y: y as u32,
                w: w as u32,
                h: h as u32,
            });
        }
    }

    /// An area moved unchanged (a dragged window): the client moves the pixels it has, when
    /// it takes screen-to-screen copies; else it is damage like any other.
    pub fn copied(&mut self, x: u16, y: u16, w: u16, h: u16, dx: i16, dy: i16) {
        if self.mode != Mode::Desktop {
            return;
        }
        let dst = Rect {
            x: x as u32,
            y: y as u32,
            w: w as u32,
            h: h as u32,
        };
        let (sx, sy) = (x as i32 - dx as i32, y as i32 - dy as i32);
        if self.session.can_copy() && sx >= 0 && sy >= 0 {
            // One copy per update; an earlier one not flushed yet goes first, alone.
            if let Some((d, x, y)) = self.copy.take() {
                self.session.send_copy(d, x, y);
            }
            self.copy = Some((dst, sx as u32, sy as u32));
            self.dirty.copied(dst, dx as i32, dy as i32);
        } else {
            self.dirty.add(dst);
        }
    }

    /// Nothing waits to be read from the screen copy (the compositor may write it again).
    pub fn idle(&self) -> bool {
        (self.dirty.is_empty() && self.copy.is_none()) || self.mode != Mode::Desktop
    }

    /// The whole screen is new (a mode change).
    pub fn full(&mut self, w: u32, h: u32) {
        self.dirty.resize(w, h);
        self.dirty.all();
        self.copy = None;
    }

    /// Sends the waiting damage when the output has room: each changed area once, as it is
    /// now (frames that came meanwhile are skipped, not queued), in as few updates as the
    /// client takes, so it paints a frame at once.
    fn flush_damage(&mut self, frame: Option<&Frame<'_>>) {
        let Some(f) = frame else { return };
        if (self.dirty.is_empty() && self.copy.is_none())
            || self.mode != Mode::Desktop
            || self.backlog() > BACKLOG
        {
            return;
        }
        let d = self.dirty.take();
        match self.copy.take() {
            Some((dst, sx, sy)) => {
                // What the copy uncovered (the tiles over its source) travels with it; the
                // rest (the shadow's ring) after.
                let src = Rect { x: sx, y: sy, w: dst.w, h: dst.h };
                let (near, rest): (Vec<Rect>, Vec<Rect>) =
                    d.iter().partition(|r| overlaps(r, &src));
                if !self.session.send_copy_and_bitmaps(f, dst, sx, sy, &near) {
                    self.session.send_copy(dst, sx, sy);
                    self.session.send_bitmaps(f, &near);
                }
                self.session.send_bitmaps(f, &rest);
            }
            None => self.session.send_bitmaps(f, &d),
        }
    }

    pub fn cursor(&mut self, w: u16, h: u16, hot: (u16, u16), px: &[u32]) {
        if self.mode == Mode::Desktop {
            self.session.send_pointer(hot, w, h, px);
        }
    }

    pub fn clipboard(&mut self, text: String) {
        if self.mode == Mode::Desktop {
            let m = self.clip.set_ours(text);
            self.session.send_channel("cliprdr", &m);
        }
    }

    /// Ends the session from our side (the server stops).
    pub fn close(&mut self) {
        self.session.close();
        let _ = self.write();
        self.end("server stopping");
    }
}

fn overlaps(a: &Rect, b: &Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}
