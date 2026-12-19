//! `rdpd`: the remote desktop (RDP) server. Started by the compositor when
//! `/data/etc/rdpd.conf` says `enabled = yes`, with the private channel of the desktop mirror
//! ([`vibe_proto::mirror`]) as its startup handle; it exits when that channel closes (the
//! setting turned off, or the compositor gone).
//!
//! It listens on TCP port 3389 and serves one client at a time (a second one is refused while
//! the first is connected). The protocol is `vibe_rdp`'s, over TLS 1.3 with our own P-256
//! certificate ([`identity`]); the password is checked against the hash in `rdpd.conf`
//! (with the request, else on our login screen: [`login`]). Logged in, the client sees and
//! controls the desktop as it is on the Pi's monitor (mirrored), and the clipboard follows
//! both ways. Apps whose sound goes to the remote desktop reach us through connectors the
//! compositor hands over (`vibe_rt::remoteaudio`): the newest stream plays on the client
//! (`rdpsnd`), converted to a format it takes.
//!
//! Exit codes: 0 stopped, 2 no mirror channel, 3 cannot listen, no entropy or no identity.

#![no_std]
#![no_main]

extern crate alloc;

mod conn;
mod identity;
mod keys;
mod login;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_proto::mirror::{ToDesktop, ToServer};
use vibe_rdp::sound::{Convert, Format};
use vibe_rdp::update::Frame;
use vibe_rt::remoteaudio::wire;
use vibe_rt::abi::{obj, signals, vm};
use vibe_rt::channel::Channel;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::net::{Ipv4Addr, SocketAddr, TcpListener};
use vibe_rt::time::Instant;
use vibe_rt::vmo::{Pixels, Vmo};
use vibe_rt::{Error, println, process};

vibe_rt::entry!(main);

const PORT: u16 = 3389;

/// The shared copy of the screen.
struct Screen {
    px: Pixels,
    width: u32,
    height: u32,
    stride: u32,
}

impl Screen {
    fn frame(&self) -> Frame<'_> {
        Frame {
            px: self.px.get(),
            width: self.width,
            height: self.height,
            stride: self.stride as usize,
        }
    }
}

/// Connectors kept (apps with sound to the remote desktop); the oldest goes first.
const MAX_CONNECTORS: usize = 16;

/// The sound stream playing on the client.
struct Stream {
    ch: Channel,
    from: Format,
    format: u16,
    to: Format,
    convert: Convert,
    samples: Vec<i16>,
    out: Vec<u8>,
}

impl Stream {
    /// Takes what the app sent; false when the stream ended.
    fn pump(&mut self, c: &mut conn::Conn, buf: &mut Vec<u8>, hs: &mut Vec<vibe_rt::Handle>) -> bool {
        for _ in 0..64 {
            match self.ch.read(buf, hs) {
                Ok(()) => {}
                Err(Error::SHOULD_WAIT) => return true,
                Err(_) => return false,
            }
            match wire::parse(buf) {
                Some(wire::FromApp::Pcm(b)) => {
                    self.samples.clear();
                    self.samples
                        .extend(b.chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])));
                    self.out.clear();
                    self.convert.push(&self.samples, &mut self.out);
                    c.play(self.format, self.to.channels as usize * 2, &self.out);
                }
                Some(wire::FromApp::Stop) => self.convert.reset(),
                None => return false,
            }
        }
        true
    }
}

/// A stream asked for on a connector: accepted (answered READY) when the client's sound is
/// ready, else closed (the app plays elsewhere).
fn open_stream(c: Option<&conn::Conn>, msg: &[u8], h: vibe_rt::Handle) -> Option<Stream> {
    let ch = Channel::from_handle(h);
    let (rate, channels) = wire::parse_open(msg)?;
    let (format, to) = c?.sound_format(rate, channels as u16)?;
    ch.write(&[wire::READY], &mut Vec::new()).ok()?;
    let from = Format {
        rate,
        channels: channels as u16,
    };
    println!(
        "rdpd: sound: {} Hz, {} channel(s){}",
        rate,
        channels,
        if from == to {
            String::new()
        } else {
            alloc::format!(" as {} Hz, {} channel(s)", to.rate, to.channels)
        }
    );
    Some(Stream {
        ch,
        from,
        format,
        to,
        convert: Convert::new(from, to),
        samples: Vec::new(),
        out: Vec::new(),
    })
}

fn password() -> Option<String> {
    let t = vibe_rt::fs::read(vibe_rdp::conf::PATH).ok()?;
    vibe_rdp::conf::parse(core::str::from_utf8(&t).ok()?).password
}

fn send(chan: &Channel, m: &ToDesktop) {
    let _ = chan.write(&m.encode(), &mut Vec::new());
}

fn main() -> i32 {
    let Some(chan) = process::take_startup_handle_of_type(obj::CHANNEL).map(Channel::from_handle)
    else {
        println!("rdpd: no desktop channel (the compositor starts rdpd)");
        return 2;
    };
    if !vibe_rt::random::available() {
        println!("rdpd: no entropy source: not started");
        return 3;
    }
    let id = match identity::load_or_create() {
        Ok(i) => i,
        Err(e) => {
            println!("rdpd: {}: not started", e);
            return 3;
        }
    };
    let fingerprint = identity::fingerprint(&id.cert);
    let tls_key = match vibe_crypto::p256::SigningKey::from_bytes(&id.key.to_bytes()) {
        Some(k) => vibe_tls::SigningKey::EcdsaP256(k),
        None => return 3,
    };
    let tls_config = Arc::new(vibe_tls::ServerConfig::new(alloc::vec![id.cert], tls_key));
    let listener = match TcpListener::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, PORT)) {
        Ok(l) => l,
        Err(e) => {
            println!("rdpd: cannot listen on port {}: {:?}", PORT, e);
            return 3;
        }
    };
    println!(
        "rdpd: listening on port {}, certificate SHA-256 {}{}",
        PORT,
        fingerprint,
        if password().is_none() {
            " (no password set yet: nobody can log in)"
        } else {
            ""
        }
    );

    let mut screen: Option<Screen> = None;
    let mut conn: Option<conn::Conn> = None;
    let mut connectors: Vec<Channel> = Vec::new();
    let mut stream: Option<Stream> = None;
    // An update from the compositor is being read (its `Done` not sent yet).
    let mut reading = false;
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    loop {
        // The compositor's messages.
        loop {
            hs.clear();
            match chan.read(&mut buf, &mut hs) {
                Ok(()) => {}
                Err(Error::SHOULD_WAIT) => break,
                Err(Error::PEER_CLOSED) => {
                    println!("rdpd: stopping (the desktop closed our channel)");
                    if let Some(c) = conn.as_mut() {
                        c.close();
                    }
                    return 0;
                }
                Err(e) => {
                    println!("rdpd: desktop channel: {:?}", e);
                    return 0;
                }
            }
            match ToServer::decode(&buf) {
                Ok(ToServer::Screen {
                    width,
                    height,
                    stride,
                }) => {
                    let Some(h) = hs.pop() else { continue };
                    let vmo = Vmo::from_handle(h);
                    let len = (stride as usize * height as usize * 4)
                        .div_ceil(vm::PAGE_SIZE)
                        * vm::PAGE_SIZE;
                    match vmo.map(0, len, vm::READ) {
                        Ok(m) => {
                            screen = Some(Screen {
                                px: Pixels::new(m, false),
                                width,
                                height,
                                stride,
                            });
                            if let Some(c) = conn.as_mut() {
                                c.full(width, height);
                            }
                        }
                        Err(e) => println!("rdpd: cannot map the screen: {:?}", e),
                    }
                }
                Ok(ToServer::Copy { x, y, w, h, dx, dy }) => {
                    if let Some(c) = conn.as_mut() {
                        c.copied(x, y, w, h, dx, dy);
                    }
                }
                Ok(ToServer::Damage(rects)) => {
                    if let Some(c) = conn.as_mut() {
                        c.damage(&rects);
                    }
                    // An update ends here: the compositor writes no more until we are done
                    // reading the copy.
                    reading = true;
                }
                Ok(ToServer::Cursor {
                    w,
                    h,
                    hot_x,
                    hot_y,
                    px,
                }) => {
                    if let Some(c) = conn.as_mut() {
                        c.cursor(w, h, (hot_x, hot_y), &px);
                    }
                }
                Ok(ToServer::Clipboard(t)) => {
                    if let Some(c) = conn.as_mut() {
                        c.clipboard(t);
                    }
                }
                Ok(ToServer::AudioClient) => {
                    if let Some(h) = hs.pop() {
                        if connectors.len() >= MAX_CONNECTORS {
                            connectors.remove(0);
                        }
                        connectors.push(Channel::from_handle(h));
                    }
                }
                Err(_) => println!("rdpd: bad message from the desktop"),
            }
        }
        // New connections: one at a time.
        loop {
            match listener.accept_deadline(Some(Instant::from_nanos(0))) {
                Ok((sock, peer)) => {
                    if conn.is_some() {
                        println!("rdpd: {} refused: a session is already open", peer);
                        continue;
                    }
                    let (w, h) = screen.as_ref().map_or((1280, 800), |s| (s.width, s.height));
                    conn = Some(conn::Conn::new(
                        sock,
                        alloc::format!("{}", peer),
                        tls_config.clone(),
                        w,
                        h,
                        password(),
                    ));
                }
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => {
                    println!("rdpd: accept: {:?}", e);
                    break;
                }
            }
        }
        // Sound: streams asked for on the connectors (the newest replaces the one playing),
        // then the samples of the one playing.
        let mut k = 0;
        while k < connectors.len() {
            let mut keep = true;
            for _ in 0..8 {
                hs.clear();
                match connectors[k].read(&mut buf, &mut hs) {
                    Ok(()) => {
                        if let Some(h) = hs.pop()
                            && let Some(s) = open_stream(conn.as_ref(), &buf, h)
                        {
                            stream = Some(s);
                        }
                    }
                    Err(Error::SHOULD_WAIT) => break,
                    Err(_) => {
                        keep = false;
                        break;
                    }
                }
            }
            if keep {
                k += 1;
            } else {
                connectors.remove(k);
            }
        }
        if let Some(s) = stream.as_mut() {
            let alive = match conn.as_mut() {
                Some(c) if c.sound_format(s.from.rate, s.from.channels).is_some() => {
                    s.pump(c, &mut buf, &mut hs)
                }
                _ => false,
            };
            if !alive {
                // Closing it tells the app (it plays elsewhere).
                stream = None;
            }
        }
        // The client.
        if let Some(c) = conn.as_mut() {
            let f = screen.as_ref().map(|s| s.frame());
            c.step(f.as_ref(), &chan);
            for m in c.to_desktop.drain(..) {
                send(&chan, &m);
            }
            if c.dead {
                conn = None;
            }
        }
        if reading && conn.as_ref().is_none_or(|c| c.idle()) {
            send(&chan, &ToDesktop::Done);
            reading = false;
        }
        // Wait for any of them.
        let mut items = Vec::with_capacity(4 + connectors.len());
        items.push(wait_item(&chan, signals::READABLE | signals::PEER_CLOSED));
        items.push(wait_item(&listener, signals::READABLE));
        for c in &connectors {
            items.push(wait_item(c, signals::READABLE | signals::PEER_CLOSED));
        }
        if let Some(s) = stream.as_ref() {
            items.push(wait_item(&s.ch, signals::READABLE | signals::PEER_CLOSED));
        }
        let mut deadline = None;
        if let Some(c) = conn.as_ref() {
            let mut want = signals::READABLE | signals::PEER_CLOSED;
            if c.wants_write() {
                want |= signals::WRITABLE;
            }
            items.push(wait_item(c.socket(), want));
            deadline = c.deadline();
        }
        match wait_many(&mut items, deadline) {
            Ok(_) | Err(Error::TIMED_OUT) => {}
            Err(e) => {
                println!("rdpd: wait failed: {:?}", e);
                return 1;
            }
        }
    }
}
