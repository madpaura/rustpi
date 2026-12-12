//! Finding cameras: an ONVIF WS-Discovery probe to the LAN's broadcast address, then to every
//! address of our /24 directly, then the answers for a few seconds. Why both: this network
//! stack sends no multicast, and a Tapo C510W answers a probe sent to it directly but not our
//! broadcast one (it answers a PC's; cause not found). Each probe has its own message id:
//! WS-Discovery devices ignore an id they have seen. The direct probes are paced at
//! [`PER_SECOND`]: each waits inside the stack for ARP, the stack's ARP table follows 32
//! addresses at a time (an absent one for about 4 s) and its queue drops what does not fit, so
//! a faster sweep would lose probes and delay everyone's traffic. A C510W's answer is 2.7 KB,
//! two IP fragments, which the stack puts back together (`vibe_net::reasm`).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use cctv::discovery::{self, Found};
use vibe_rt::channel::Channel;
use vibe_rt::net::{Ipv4Addr, SocketAddr, UdpSocket};
use vibe_rt::sync::Mutex;
use vibe_rt::time::{Duration, Instant};

const LISTEN: Duration = Duration::from_secs(3);
/// Direct probes per second.
pub const PER_SECOND: usize = 8;

pub struct Search {
    /// `None` while searching; then what answered, or why nothing could be sent.
    pub result: Mutex<Option<Result<Vec<Found>, String>>>,
    /// Percent of the sweep done.
    pub progress: AtomicU32,
    /// Cameras found so far (shown while it runs).
    pub so_far: AtomicU32,
    done: Channel,
}

impl Search {
    pub fn new(done: Channel) -> Arc<Search> {
        Arc::new(Search { result: Mutex::new(None), progress: AtomicU32::new(0), so_far: AtomicU32::new(0), done })
    }
}

pub fn run(s: Arc<Search>) {
    let r = search(&s);
    *s.result.lock() = Some(r);
    let _ = s.done.write(&[1], &mut Vec::new());
}

fn uuid() -> String {
    let mut id = [0u8; 16];
    let _ = vibe_rt::random::fill(&mut id);
    let mut s = String::new();
    for (i, b) in id.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&alloc::format!("{b:02x}"));
    }
    s
}

fn search(s: &Search) -> Result<Vec<Found>, String> {
    let iface = vibe_rt::net::interface().map_err(|e| alloc::format!("no network ({e:?})"))?;
    if iface.addr.is_none() {
        return Err(String::from("the network is not configured yet"));
    }
    let mut sock = UdpSocket::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| alloc::format!("{e:?}"))?;
    let me = iface.addr.map(|(a, _)| a).unwrap_or(Ipv4Addr::UNSPECIFIED);
    let o = me.octets();
    let mut targets: Vec<Ipv4Addr> = alloc::vec![Ipv4Addr::BROADCAST];
    targets.extend((1..255u8).map(|d| Ipv4Addr::new(o[0], o[1], o[2], d)).filter(|a| *a != me));
    let mut found: Vec<Found> = Vec::new();
    let mut buf = alloc::vec![0u8; 16 * 1024];
    let started = Instant::now();
    let mut listen = |sock: &mut UdpSocket, d: Duration, found: &mut Vec<Found>| {
        let until = Instant::now() + d;
        while Instant::now() < until {
            sock.set_read_timeout(Some(until - Instant::now()));
            match sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Some(f) = discovery::parse(&buf[..n])
                        && !found.iter().any(|x| x.host == f.host)
                    {
                        found.push(f);
                    }
                }
                Err(_) => break,
            }
        }
    };
    let n = targets.len();
    for (k, batch) in targets.chunks(PER_SECOND).enumerate() {
        for &t in batch {
            // A fresh message id each: a camera that got the broadcast copy (and did not answer
            // it) would take a direct one with the same id for a repeat and ignore it too.
            let _ = sock.send_to(&discovery::probe(&uuid()), SocketAddr::v4(t, discovery::PORT));
        }
        listen(&mut sock, Duration::from_secs(1), &mut found);
        s.progress.store((((k + 1) * PER_SECOND).min(n) * 100 / n) as u32, Ordering::Relaxed);
        s.so_far.store(found.len() as u32, Ordering::Relaxed);
    }
    listen(&mut sock, LISTEN, &mut found);
    found.sort_by_key(|f| Ipv4Addr::parse(&f.host).map(|a| a.octets()));
    vibe_rt::println!("cctv: search: {} camera(s) in {} ms", found.len(), started.elapsed().as_millis());
    Ok(found)
}
