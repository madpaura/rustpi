//! `cargo xtask bench-peer`: the host end of `/bin/bench net --peer HOST:PORT` (throughput and
//! round trips between the guest or a board and this machine), and the same server for the test
//! suite (`netserve` starts one on 127.0.0.1 and passes its port as `benchpeer=PORT`).
//!
//! Protocol, one request per connection: the client sends an operation byte and a
//! little-endian `u64`:
//! * `D` n: the server sends n bytes and closes (download);
//! * `U` n: the server reads n bytes, then sends the count it received as a `u64` (upload: the
//!   client stops its clock when the count arrives, so the time includes the last byte);
//! * `P` n: the server echoes until the client closes (round trips; n unused).
//!
//! No authentication: anyone reaching the port can make this machine send or swallow up to
//! [`MAX_BYTES`] per connection. The default bind is every interface (a board on the LAN has to
//! reach it); `--bind 127.0.0.1` keeps it local.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Default port (iperf3's, so a firewall rule for it may already exist).
pub const PORT: u16 = 5201;
/// Most bytes one request may move (a typo must not stream forever).
const MAX_BYTES: u64 = 16 << 30;

const HELP: &str = "\
usage: cargo xtask bench-peer [--port N] [--bind ADDR]

The host end of the guest's network benchmark: run this, then on the board
`bench net --peer THIS_MACHINE:PORT` (default port 5201, every interface).
No authentication: stop it when the measurements are done.
";

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut port = PORT;
    let mut bind = String::from("0.0.0.0");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |n: &str| it.next().cloned().ok_or(format!("{n} needs a value"));
        match a.as_str() {
            "--port" => {
                port = val("--port")?
                    .parse()
                    .map_err(|_| "--port: not a port number".to_string())?
            }
            "--bind" => bind = val("--bind")?,
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            other => return Err(format!("bench-peer: unknown argument {other}\n{HELP}")),
        }
    }
    let l = TcpListener::bind((bind.as_str(), port)).map_err(|e| format!("{bind}:{port}: {e}"))?;
    eprintln!(
        "xtask: bench peer on {bind}:{port} (no authentication; Ctrl-C to stop). On the board: \
         bench net --peer THIS_MACHINE:{port}"
    );
    for c in l.incoming().flatten() {
        let from = c.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        thread::spawn(move || match serve(c) {
            Ok(Some((op, n))) => eprintln!("xtask: bench peer: {from} {op} {n} bytes"),
            Ok(None) => {}
            Err(e) => eprintln!("xtask: bench peer: {from}: {e}"),
        });
    }
    Ok(ExitCode::SUCCESS)
}

/// Serves `l` on background threads until `stop` is set (the test suite's peer).
pub fn spawn(l: TcpListener, stop: Arc<AtomicBool>) {
    let _ = l.set_nonblocking(true);
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match l.accept() {
                Ok((c, _)) => {
                    let _ = c.set_nonblocking(false);
                    thread::spawn(move || {
                        let _ = serve(c);
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    });
}

/// One connection: returns what it did (`None` for round trips).
fn serve(mut c: TcpStream) -> Result<Option<(&'static str, u64)>, String> {
    let _ = c.set_nodelay(true);
    // A client that connects and says nothing must not hold a thread forever.
    let _ = c.set_read_timeout(Some(Duration::from_secs(60)));
    let mut req = [0u8; 9];
    c.read_exact(&mut req)
        .map_err(|e| format!("request: {e}"))?;
    let n = u64::from_le_bytes(req[1..].try_into().unwrap());
    if n > MAX_BYTES {
        return Err(format!("{n} bytes asked (at most {MAX_BYTES})"));
    }
    let mut buf = vec![0u8; 256 << 10];
    match req[0] {
        b'D' => {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = (i * 7 + (i >> 9)) as u8;
            }
            let mut left = n;
            while left > 0 {
                let k = left.min(buf.len() as u64) as usize;
                c.write_all(&buf[..k]).map_err(|e| format!("send: {e}"))?;
                left -= k as u64;
            }
            Ok(Some(("sent", n)))
        }
        b'U' => {
            let mut got = 0u64;
            while got < n {
                let k = (n - got).min(buf.len() as u64) as usize;
                match c.read(&mut buf[..k]) {
                    Ok(0) => break,
                    Ok(r) => got += r as u64,
                    Err(e) => return Err(format!("receive: {e}")),
                }
            }
            c.write_all(&got.to_le_bytes())
                .map_err(|e| format!("reply: {e}"))?;
            Ok(Some(("received", got)))
        }
        b'P' => loop {
            match c.read(&mut buf[..4096]) {
                Ok(0) => return Ok(None),
                Ok(r) => c.write_all(&buf[..r]).map_err(|e| format!("echo: {e}"))?,
                Err(e) => return Err(format!("echo: {e}")),
            }
        },
        op => Err(format!("unknown operation {op:#x}")),
    }
}
