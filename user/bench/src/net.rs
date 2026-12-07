//! TCP: the stack alone over loopback, then the real link to `cargo xtask bench-peer`.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use vibe_rt::thread;
use vibe_rt::time::{Duration, Instant};

use crate::{Opts, Report};

const BUF: usize = 64 << 10;

fn err(what: &'static str) -> impl Fn(vibe_rt::Error) -> String {
    move |e| format!("{what}: {e:?}")
}

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    loopback(r, o)?;
    if r.stop() {
        return Ok(());
    }
    match &o.peer {
        Some(p) => peer(r, o, p),
        None => {
            r.note(
                "net",
                "no --peer: run `cargo xtask bench-peer` on a computer, then `bench net --peer \
                 ITS_ADDRESS:5201` for the real link",
            );
            Ok(())
        }
    }
}

fn loopback(r: &mut Report, o: &Opts) -> Result<(), String> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(err("listen"))?;
    let port = l.local_addr().map_err(err("listen"))?.port;
    let to = SocketAddr::v4(Ipv4Addr::LOCALHOST, port);
    let size = o.size;

    // Throughput: one connection, the receiver counts until the end of the stream.
    let rx = thread::spawn(move || -> Result<(usize, TcpListener), String> {
        let (mut c, _) = l.accept().map_err(err("accept"))?;
        let mut buf = vec![0u8; BUF];
        let mut n = 0;
        loop {
            match c.read(&mut buf).map_err(err("receive"))? {
                0 => return Ok((n, l)),
                k => n += k,
            }
        }
    })
    .map_err(|e| format!("thread: {e:?}"))?;
    let t = Instant::now();
    let mut c = TcpStream::connect(to).map_err(err("connect"))?;
    let buf = vec![0x42u8; BUF];
    let mut left = size;
    while left > 0 {
        let k = left.min(BUF);
        c.write_all(&buf[..k]).map_err(err("send"))?;
        left -= k;
    }
    c.shutdown(Shutdown::Write).map_err(err("shutdown"))?;
    let (got, l) = rx.join().map_err(|e| format!("join: {e:?}"))??;
    let el = t.elapsed();
    drop(c);
    if got != size {
        return Err(format!("loopback: {got} of {size} bytes arrived"));
    }
    r.add(
        "net",
        &format!("TCP loopback, {} MiB", size >> 20),
        size as f64 / el.as_secs_f64().max(1e-9) / 1e6,
        "MB/s",
    );

    // Round trips: 32 bytes there and back.
    let n = if o.quick { 200 } else { 5000 };
    let echo = thread::spawn(move || -> Result<TcpListener, String> {
        let (mut c, _) = l.accept().map_err(err("accept"))?;
        let mut b = [0u8; 64];
        loop {
            match c.read(&mut b).map_err(err("echo"))? {
                0 => return Ok(l),
                k => c.write_all(&b[..k]).map_err(err("echo"))?,
            }
        }
    })
    .map_err(|e| format!("thread: {e:?}"))?;
    let mut c = TcpStream::connect(to).map_err(err("connect"))?;
    let us = round_trips(&mut c, n)?;
    drop(c);
    let l = echo.join().map_err(|e| format!("join: {e:?}"))??;
    r.add("net", "TCP loopback round trip, 32 bytes", us, "us");

    // Connections: connect, accepted, both closed.
    let k = if o.quick { 20 } else { 300 };
    let acc = thread::spawn(move || -> Result<(), String> {
        for _ in 0..k {
            let (c, _) = l.accept().map_err(err("accept"))?;
            drop(c);
        }
        Ok(())
    })
    .map_err(|e| format!("thread: {e:?}"))?;
    let t = Instant::now();
    for _ in 0..k {
        drop(TcpStream::connect(to).map_err(err("connect"))?);
    }
    acc.join().map_err(|e| format!("join: {e:?}"))??;
    r.add(
        "net",
        "TCP loopback connections",
        k as f64 / t.elapsed().as_secs_f64().max(1e-9),
        "conn/s",
    );
    Ok(())
}

/// Microseconds per 32-byte round trip on an echoing connection (after a warm-up).
fn round_trips(c: &mut TcpStream, n: u32) -> Result<f64, String> {
    let msg = [7u8; 32];
    let mut b = [0u8; 32];
    let mut once = |c: &mut TcpStream| -> Result<(), String> {
        c.write_all(&msg).map_err(err("send"))?;
        let mut got = 0;
        while got < msg.len() {
            match c.read(&mut b[got..]).map_err(err("receive"))? {
                0 => return Err(String::from("the peer closed")),
                k => got += k,
            }
        }
        Ok(())
    };
    for _ in 0..10 {
        once(c)?;
    }
    let t = Instant::now();
    for _ in 0..n {
        once(c)?;
    }
    Ok(t.elapsed().as_secs_f64() * 1e6 / n as f64)
}

fn connect(addr: &SocketAddr) -> Result<TcpStream, String> {
    let mut c = TcpStream::connect_timeout(addr, Duration::from_secs(5))
        .map_err(|e| format!("{addr}: {e:?} (is `cargo xtask bench-peer` running there?)"))?;
    c.set_read_timeout(Some(Duration::from_secs(30)));
    c.set_write_timeout(Some(Duration::from_secs(30)));
    Ok(c)
}

fn request(op: u8, n: u64) -> [u8; 9] {
    let mut q = [0u8; 9];
    q[0] = op;
    q[1..].copy_from_slice(&n.to_le_bytes());
    q
}

fn peer(r: &mut Report, o: &Opts, p: &str) -> Result<(), String> {
    let addrs: Vec<SocketAddr> = p
        .to_socket_addrs()
        .map_err(|e| format!("--peer {p}: {e:?} (HOST:PORT)"))?;
    let addr = *addrs.first().ok_or(format!("--peer {p}: no address"))?;
    if let Ok(i) = vibe_rt::net::interface() {
        r.note(
            "net",
            &format!(
                "peer {addr} over {}",
                if i.wireless {
                    "WiFi"
                } else {
                    "the wired interface"
                }
            ),
        );
    }
    let size = o.size as u64;
    // Random bytes, as compressed or encrypted data would be (zeros would flatter any link
    // that compresses, and some hardware behaves differently with them).
    let mut buf = vec![0u8; BUF];
    let mut g = crate::Rng::new(11);
    for b in buf.as_chunks_mut::<8>().0 {
        *b = g.next_u64().to_le_bytes();
    }

    // Download: from the request to the last byte.
    let t = Instant::now();
    let mut c = connect(&addr)?;
    c.write_all(&request(b'D', size)).map_err(err("request"))?;
    let mut got = 0u64;
    let mut reads = 0u32;
    loop {
        match c.read(&mut buf).map_err(err("download"))? {
            0 => break,
            k => got += k as u64,
        }
        reads += 1;
        if reads.is_multiple_of(64) && r.stop() {
            return Ok(());
        }
    }
    let el = t.elapsed();
    drop(c);
    if got != size {
        return Err(format!("download: {got} of {size} bytes"));
    }
    r.add(
        "net",
        &format!("TCP download from the peer, {} MiB", size >> 20),
        mbps(size, el),
        "Mbit/s",
    );
    if r.stop() {
        return Ok(());
    }

    // Upload: until the peer says how much it received.
    let t = Instant::now();
    let mut c = connect(&addr)?;
    c.write_all(&request(b'U', size)).map_err(err("request"))?;
    let mut left = size;
    while left > 0 {
        let k = left.min(BUF as u64) as usize;
        c.write_all(&buf[..k]).map_err(err("upload"))?;
        left -= k as u64;
        if left.is_multiple_of(4 << 20) && r.stop() {
            return Ok(());
        }
    }
    let mut ack = [0u8; 8];
    let mut have = 0;
    while have < 8 {
        match c.read(&mut ack[have..]).map_err(err("upload reply"))? {
            0 => return Err(String::from("upload: the peer closed without a reply")),
            k => have += k,
        }
    }
    let el = t.elapsed();
    drop(c);
    let took = u64::from_le_bytes(ack);
    if took != size {
        return Err(format!("upload: the peer received {took} of {size} bytes"));
    }
    r.add(
        "net",
        &format!("TCP upload to the peer, {} MiB", size >> 20),
        mbps(size, el),
        "Mbit/s",
    );

    let mut c = connect(&addr)?;
    c.write_all(&request(b'P', 0)).map_err(err("request"))?;
    let us = round_trips(&mut c, if o.quick { 50 } else { 500 })?;
    let _ = c.shutdown(Shutdown::Write);
    r.add("net", "TCP round trip to the peer, 32 bytes", us, "us");
    Ok(())
}

fn mbps(bytes: u64, t: Duration) -> f64 {
    bytes as f64 * 8.0 / t.as_secs_f64().max(1e-9) / 1e6
}
