//! DHCP client against a scripted server.

mod common;

use common::*;
use vibe_net::dhcp::{self, kind};
use vibe_net::wire::{eth, ipv4, udp};
use vibe_net::*;

const SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const OFFERED: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

fn dhcp_net(seed: u64) -> Net {
    let mut n = Net::new(1, seed);
    let now = n.now;
    n.s(0).configure_static(None, None, &[]).unwrap();
    n.s(0).start_dhcp(now);
    n.stop_on_foreign = true;
    n
}

/// Client messages on the wire since the last call: (message type, frame).
fn client_msgs(n: &mut Net) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    for f in n.foreign.drain(..) {
        let Some(e) = eth::parse(&f) else { continue };
        let Ok((h, p)) = ipv4::parse(e.payload) else {
            continue;
        };
        let Some(u) = udp::parse(p, h.src, h.dst) else {
            continue;
        };
        if u.dst_port == 67
            && let Some(k) = dhcp::message_type(u.payload)
        {
            out.push((k, u.payload.to_vec()));
        }
    }
    out
}

fn reply(n: &mut Net, req: &[u8], k: u8, lease: u32) {
    reply_as(n, req, k, lease, Form::Broadcast);
}

/// How the server addresses its reply (RFC 2131 4.1 leaves it some choice).
#[derive(Clone, Copy, Debug)]
enum Form {
    /// 255.255.255.255 to ff:ff:ff:ff:ff:ff (honours our BROADCAST flag).
    Broadcast,
    /// To the offered address and the client's MAC (ignores the flag).
    Unicast,
    /// To the subnet's broadcast address (10.0.2.255), Ethernet broadcast.
    SubnetBroadcast,
}

fn reply_as(n: &mut Net, req: &[u8], k: u8, lease: u32, form: Form) {
    let (dst_ip, dst_mac) = match form {
        Form::Broadcast => (Ipv4Addr::BROADCAST, MacAddr::BROADCAST),
        Form::Unicast => (OFFERED, mac(1)),
        Form::SubnetBroadcast => (Ipv4Addr::new(10, 0, 2, 255), MacAddr::BROADCAST),
    };
    let msg = dhcp::server_reply(
        req,
        k,
        OFFERED,
        SERVER,
        Ipv4Addr::new(255, 255, 255, 0),
        SERVER,
        DNS,
        lease,
    )
    .unwrap();
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
    f.extend_from_slice(&msg);
    let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
    udp::emit(&mut f[o..], SERVER, dst_ip, 67, 68, msg.len());
    ipv4::emit(
        &mut f[eth::HEADER_LEN..],
        SERVER,
        dst_ip,
        ipv4::PROTO_UDP,
        64,
        1,
        udp::HEADER_LEN + msg.len(),
    );
    eth::emit(
        &mut f,
        dst_mac,
        MacAddr([0x52, 0x55, 10, 0, 2, 2]),
        eth::TYPE_IPV4,
    );
    n.inject(0, f);
}

/// Option `code` of a DHCP message.
fn option(m: &[u8], code: u8) -> Option<Vec<u8>> {
    let mut o = &m[240..];
    while let Some(&c) = o.first() {
        match c {
            0 => {
                o = &o[1..];
                continue;
            }
            255 => return None,
            _ => {}
        }
        let len = *o.get(1)? as usize;
        let v = o.get(2..2 + len)?;
        if c == code {
            return Some(v.to_vec());
        }
        o = &o[2 + len..];
    }
    None
}

fn xid(m: &[u8]) -> u32 {
    u32::from_be_bytes([m[4], m[5], m[6], m[7]])
}

/// A stack whose link is down from the start (the Banana Pi: the PHY negotiates for ~15 s).
fn late_link_net(seed: u64) -> Net {
    let mut n = Net::new(1, seed);
    let now = n.now;
    n.s(0).set_link(false, now);
    n.s(0).configure_static(None, None, &[]).unwrap();
    n.s(0).start_dhcp(now);
    n.s(0).set_dhcp_trace(true);
    n.stop_on_foreign = true;
    n
}

/// Runs `d` with the link down: nothing may be sent, no deadline may wake us.
fn link_down_for(n: &mut Net, d: u64) {
    assert_eq!(n.s(0).next_deadline(), None, "a deadline while the link is down");
    n.run_for(d);
    assert!(
        client_msgs(n).is_empty(),
        "a DHCP message went out without a link"
    );
}

/// The board's sequence: link down at boot, up 15 s later, then the server answers in `form`.
/// The lease must arrive right after link-up (no back-off carried over).
fn late_link_then(form: Form, seed: u64) {
    let mut n = late_link_net(seed);
    link_down_for(&mut n, 15 * S);
    let up = n.now;
    n.s(0).set_link(true, up);
    let ok = n.run_until(10 * S, |n| {
        for (k, m) in client_msgs(n) {
            match k {
                kind::DISCOVER => reply_as(n, &m, kind::OFFER, 3600, form),
                kind::REQUEST => reply_as(n, &m, kind::ACK, 3600, form),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    });
    assert!(ok, "{form:?}: no lease");
    assert!(n.now - up < 10 * MS, "{form:?}: bound {} ms after link-up", (n.now - up) / MS);
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
    // The trace saw both replies taken, with how they were addressed.
    let mut notes = Vec::new();
    n.s(0).take_dhcp_notes(&mut notes);
    let taken: Vec<_> = notes
        .iter()
        .filter_map(|x| match x {
            dhcp::Note::Received {
                kind, rx, dropped: None, ..
            } => Some((*kind, rx.dst, rx.eth_broadcast)),
            _ => None,
        })
        .collect();
    assert_eq!(taken.len(), 2, "{form:?}: {notes:?}");
    assert_eq!(taken[0].0, kind::OFFER);
    assert_eq!(taken[1].0, kind::ACK);
    let text: Vec<String> = notes.iter().map(|x| x.to_string()).collect();
    assert!(text.iter().any(|t| t.contains("sent DISCOVER #1")), "{text:?}");
    assert!(text.iter().any(|t| t.contains("-> bound")), "{text:?}");
}

#[test]
fn late_link_broadcast_replies() {
    late_link_then(Form::Broadcast, 11);
}

#[test]
fn late_link_unicast_replies() {
    late_link_then(Form::Unicast, 12);
}

#[test]
fn late_link_subnet_broadcast_replies() {
    late_link_then(Form::SubnetBroadcast, 13);
}

#[test]
fn link_up_starts_over_with_a_new_transaction() {
    // The link reads up at first (QEMU, or a driver that reports late), DISCOVERs go
    // unanswered, the link drops at 1 s and comes back 15 s later.
    let mut n = dhcp_net(14);
    let mut early = Vec::new();
    n.run_until(8 * S, |n| {
        for (k, m) in client_msgs(n) {
            if k == kind::DISCOVER {
                early.push(m);
            }
        }
        early.len() == 2
    });
    assert_eq!(early.len(), 2);
    let now = n.now;
    n.s(0).set_link(false, now);
    link_down_for(&mut n, 15 * S);
    let up = n.now;
    n.s(0).set_link(true, up);
    let mut first = None;
    n.run_until(S, |n| {
        if let Some((k, m)) = client_msgs(n).into_iter().next() {
            first = Some((n.now, k, m));
        }
        first.is_some()
    });
    let (t, k, m) = first.expect("nothing sent after link-up");
    assert_eq!(k, kind::DISCOVER);
    assert_eq!(t, up, "DISCOVER {} ms after link-up", (t - up) / MS);
    assert_ne!(xid(&m), xid(&early[0]), "the old transaction was kept");
    assert_eq!(u16::from_be_bytes([m[8], m[9]]), 0, "secs carried over");
    // A late reply to the old transaction is not taken.
    reply(&mut n, &early[1], kind::OFFER, 3600);
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Selecting));
    // The back-off starts again: the next DISCOVER a second (±250 ms) later.
    let mut next = None;
    n.run_until(10 * S, |n| {
        if !client_msgs(n).is_empty() {
            next = Some(n.now);
        }
        next.is_some()
    });
    let gap = next.unwrap() - up;
    assert!(
        (750 * MS..=1250 * MS).contains(&gap),
        "retransmission after {} ms",
        gap / MS
    );
    // And the current transaction completes.
    assert!(serve(&mut n, 3600, 10 * S));
}

#[test]
fn retransmissions_follow_rfc2131() {
    let mut n = dhcp_net(15);
    let t0 = n.now;
    let mut at = Vec::new();
    n.run_until(400 * S, |n| {
        for (k, _) in client_msgs(n) {
            assert_eq!(k, kind::DISCOVER);
            at.push(n.now);
        }
        at.len() == 20
    });
    // A second apart while settling (the first 10 s) ...
    let settling = at.iter().filter(|&&t| t < t0 + dhcp::SETTLE).count();
    assert!((8..=14).contains(&settling), "{settling} messages while settling");
    let gaps: Vec<u64> = at.windows(2).map(|w| (w[1] - w[0]) / MS).collect();
    assert!(gaps[..settling - 1].iter().all(|g| (750..=1250).contains(g)), "{gaps:?}");
    // ... then RFC 2131: 4 s doubling to 64 s, each ±1 s (the first of these is the delay
    // set by the last message sent while settling).
    let rfc = &gaps[settling..];
    let want = [4000u64, 8000, 16000, 32000, 64000, 64000];
    for (g, w) in rfc.iter().zip(want) {
        assert!(*g >= w - 1000 && *g <= w + 1000, "gaps {gaps:?}");
    }
    // Randomised: not all exactly on the base.
    assert!(rfc.iter().zip(want).any(|(g, w)| *g != w), "{gaps:?}");
}

/// Binds, then flaps the link: the lease is confirmed by INIT-REBOOT. Returns the REQUEST.
fn flap(n: &mut Net) -> Vec<u8> {
    assert!(serve(n, 3600, S));
    let now = n.now;
    n.s(0).set_link(false, now);
    link_down_for(n, 3 * S);
    // The address stays while the link is down (connections survive a short flap).
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
    let up = n.now;
    n.s(0).set_link(true, up);
    let mut req = None;
    n.run_until(S, |n| {
        if let Some((k, m)) = client_msgs(n).into_iter().next() {
            req = Some((n.now, k, m));
        }
        req.is_some()
    });
    let (t, k, m) = req.expect("nothing after link-up");
    assert_eq!(t, up);
    assert_eq!(k, kind::REQUEST);
    assert_eq!(option(&m, 50), Some(OFFERED.0.to_vec()), "requested address");
    assert_eq!(option(&m, 54), None, "INIT-REBOOT carries no server id");
    assert_eq!(&m[12..16], &[0, 0, 0, 0], "ciaddr");
    assert_eq!(m[10] & 0x80, 0x80, "BROADCAST flag");
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Requesting));
    m
}

#[test]
fn link_flap_confirms_the_lease() {
    let mut n = dhcp_net(16);
    let m = flap(&mut n);
    reply_as(&mut n, &m, kind::ACK, 3600, Form::Unicast);
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Bound));
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
}

#[test]
fn link_flap_nak_starts_over() {
    let mut n = dhcp_net(17);
    let m = flap(&mut n);
    reply(&mut n, &m, kind::NAK, 3600);
    assert_eq!(n.s(0).addr(), None, "a NAK must drop the address");
    assert!(serve(&mut n, 3600, 10 * S));
}

#[test]
fn link_flap_without_answer_keeps_the_lease() {
    let mut n = dhcp_net(18);
    n.s(0).set_dhcp_trace(true);
    flap(&mut n);
    let t0 = n.now;
    let mut requests = 1;
    n.run_until(120 * S, |n| {
        requests += client_msgs(n).len();
        n.s(0).info().dhcp == Some(dhcp::State::Bound)
    });
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Bound));
    // A REQUEST a second while settling (10 s), three more on the RFC back-off (4 s, 8 s),
    // then the lease is kept 16 s after the last: about 38 s after link-up.
    assert!((11..=16).contains(&requests), "{requests} REQUESTs");
    let mut notes = Vec::new();
    n.s(0).take_dhcp_notes(&mut notes);
    let kept = notes
        .iter()
        .find_map(|x| match x {
            dhcp::Note::State { at, why, .. } if why.contains("keeping the lease") => Some(*at),
            _ => None,
        })
        .expect("no note about keeping the lease");
    assert!(
        (30 * S..46 * S).contains(&(kept - t0)),
        "kept after {} s",
        (kept - t0) / S
    );
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
    // Back to the lease's own timers: next deadline is T1.
    assert!(n.s(0).next_deadline().unwrap() > n.now + 1000 * S);
}

#[test]
fn trace_is_off_by_default_and_bounded() {
    let mut n = dhcp_net(19);
    n.stop_on_foreign = false;
    n.run_for(100 * S);
    let mut notes = Vec::new();
    assert_eq!(n.s(0).take_dhcp_notes(&mut notes), 0);
    assert!(notes.is_empty());
    n.s(0).set_dhcp_trace(true);
    n.run_for(6000 * S);
    let lost = n.s(0).take_dhcp_notes(&mut notes);
    assert!(notes.len() <= 64 && lost > 0, "{} kept, {lost} lost", notes.len());
}

/// Answers DISCOVER with OFFER and REQUEST with ACK (or `on_request`).
fn serve(n: &mut Net, lease: u32, max: u64) -> bool {
    n.run_until(max, |n| {
        for (k, m) in client_msgs(n) {
            match k {
                kind::DISCOVER => reply(n, &m, kind::OFFER, lease),
                kind::REQUEST => reply(n, &m, kind::ACK, lease),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    })
}

#[test]
fn discover_offer_request_ack() {
    let mut n = dhcp_net(1);
    let t0 = n.now;
    assert!(serve(&mut n, 3600, 10 * S));
    assert!(n.now - t0 < 10 * MS, "bound in {} ms", (n.now - t0) / MS);
    let i = n.s(0).info();
    assert_eq!(i.addr, Some((OFFERED, 24)));
    assert_eq!(i.gateway, Some(SERVER));
    assert_eq!(i.dns[0], Some(DNS));
    assert_eq!(i.dhcp, Some(dhcp::State::Bound));
    // Idle afterwards: the next deadline is T1 (half the lease).
    let d = n.s(0).next_deadline().unwrap();
    assert!(
        d >= n.now + 1799 * S && d <= n.now + 1801 * S,
        "next deadline in {} s",
        (d - n.now) / S
    );
}

#[test]
fn lost_packets_are_retried_with_backoff() {
    let mut n = dhcp_net(2);
    let t0 = n.now;
    // Ignore the first three DISCOVERs.
    let mut ignored = Vec::new();
    n.run_until(20 * S, |n| {
        for (k, _) in client_msgs(n) {
            if k == kind::DISCOVER {
                ignored.push(n.now - t0);
            }
        }
        ignored.len() == 3
    });
    assert_eq!(ignored.len(), 3);
    // A second apart (±250 ms) while the link settles.
    let gaps: Vec<u64> = ignored.windows(2).map(|w| (w[1] - w[0]) / MS).collect();
    assert!(gaps.iter().all(|g| (750..=1250).contains(g)), "{gaps:?}");
    // Ignore the first REQUEST too.
    let mut skipped = false;
    let ok = n.run_until(60 * S, |n| {
        for (k, m) in client_msgs(n) {
            match k {
                kind::DISCOVER => reply(n, &m, kind::OFFER, 600),
                kind::REQUEST if !skipped => skipped = true,
                kind::REQUEST => reply(n, &m, kind::ACK, 600),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    });
    assert!(ok);
}

#[test]
fn renewal_rebinding_and_nak() {
    let mut n = dhcp_net(3);
    assert!(serve(&mut n, 100, S));
    let t_bound = n.now;
    // T1 = 50 s: a unicast REQUEST to the server (ARP for it first).
    let mut renew = None;
    n.run_until(100 * S, |n| {
        if !n.foreign.is_empty() {
            for (k, m) in client_msgs(n) {
                if k == kind::REQUEST {
                    renew = Some((n.now, m));
                }
            }
        }
        renew.is_some()
    });
    // The renewal goes unicast to the server: the frame is ARP'd first; our fake server does
    // not answer ARP, so the REQUEST appears only once rebinding (broadcast) starts at T2.
    let (t, m) = renew.expect("no renewal REQUEST");
    assert!(t - t_bound >= 50 * S, "renewal at {} s", (t - t_bound) / S);
    reply(&mut n, &m, kind::ACK, 100);
    assert_eq!(n.s(0).info().dhcp, Some(dhcp::State::Bound));
    assert_eq!(n.s(0).addr(), Some((OFFERED, 24)));
    // Next renewal: answer with NAK: the address is dropped and discovery restarts.
    let mut nak = false;
    n.run_until(200 * S, |n| {
        for (k, m) in client_msgs(n) {
            if k == kind::REQUEST && !nak {
                reply(n, &m, kind::NAK, 100);
                nak = true;
            }
        }
        nak
    });
    assert!(nak);
    assert_eq!(n.s(0).addr(), None);
    assert!(serve(&mut n, 100, 30 * S));
}

#[test]
fn lease_expiry_unconfigures() {
    let mut n = dhcp_net(4);
    assert!(serve(&mut n, 20, S));
    // The server disappears.
    let t0 = n.now;
    n.run_until(60 * S, |n| {
        n.foreign.clear();
        n.s(0).addr().is_none()
    });
    assert!(n.s(0).addr().is_none());
    assert!(n.now - t0 >= 20 * S && n.now - t0 < 22 * S);
}

#[test]
fn garbage_replies_are_ignored() {
    let mut n = dhcp_net(5);
    let mut r = Rng(9);
    for _ in 0..2000 {
        let len = r.below(600) as usize;
        let mut msg: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        if msg.len() > 240 && r.chance(500) {
            msg[0] = 2;
            msg[1] = 1;
            msg[2] = 6;
            msg[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        }
        let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + udp::HEADER_LEN];
        f.extend_from_slice(&msg);
        let o = eth::HEADER_LEN + ipv4::HEADER_LEN;
        udp::emit(&mut f[o..], SERVER, Ipv4Addr::BROADCAST, 67, 68, msg.len());
        ipv4::emit(
            &mut f[eth::HEADER_LEN..],
            SERVER,
            Ipv4Addr::BROADCAST,
            ipv4::PROTO_UDP,
            64,
            1,
            udp::HEADER_LEN + msg.len(),
        );
        eth::emit(&mut f, MacAddr::BROADCAST, mac(9), eth::TYPE_IPV4);
        n.inject(0, f);
    }
    assert!(n.s(0).addr().is_none());
    assert!(serve(&mut n, 3600, 10 * S));
}

/// The Banana Pi bench as measured: link down at boot, up 15 s later; for 5.5 s after that the
/// network passes nothing in either direction; then the router answers DISCOVER at once but
/// ignores the first REQUEST after its OFFER (seen once), and replies by broadcast with the
/// BROADCAST flag echoed. The lease must come within about 1.5 s of the network passing frames.
#[test]
fn board_sequence_dead_window_then_lease() {
    let mut n = late_link_net(20);
    link_down_for(&mut n, 15 * S);
    let up = n.now;
    n.s(0).set_link(true, up);
    let dead = 5_500 * MS;
    let mut sent_dead = 0;
    let mut skipped = false;
    let ok = n.run_until(30 * S, |n| {
        for (k, m) in client_msgs(n) {
            if n.now < up + dead {
                sent_dead += 1;
                continue;
            }
            match k {
                kind::DISCOVER => reply(n, &m, kind::OFFER, 43200),
                kind::REQUEST if !skipped => skipped = true,
                kind::REQUEST => reply(n, &m, kind::ACK, 43200),
                _ => {}
            }
        }
        n.s(0).addr().is_some()
    });
    assert!(ok);
    let took = n.now - up;
    assert!(
        took < dead + 2_600 * MS,
        "bound {} ms after link-up ({} messages lost while dead)",
        took / MS,
        sent_dead
    );
    assert!((4..=8).contains(&sent_dead), "{sent_dead} messages into the dead window");
}