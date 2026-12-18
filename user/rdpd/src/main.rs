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
//! both ways.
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
use vibe_rdp::update::Frame;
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
                Ok(ToServer::Damage(rects)) => {
                    if let Some(c) = conn.as_mut() {
                        c.damage(&rects);
                    }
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
        // The client.
        if let Some(c) = conn.as_mut() {
            let f = screen.as_ref().map(|s| s.frame());
            c.step(f.as_ref());
            for m in c.to_desktop.drain(..) {
                send(&chan, &m);
            }
            if c.dead {
                conn = None;
            }
        }
        // Wait for any of them.
        let mut items = Vec::with_capacity(3);
        items.push(wait_item(&chan, signals::READABLE | signals::PEER_CLOSED));
        items.push(wait_item(&listener, signals::READABLE));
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
