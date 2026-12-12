//! ARP, ICMP, UDP, loopback, routing.

mod common;

use common::*;
use vibe_net::wire::{arp, eth, icmp, ipv4, udp};
use vibe_net::*;

fn arp_requests(log: &[(u64, usize, Vec<u8>)], from: usize) -> Vec<u64> {
    log.iter()
        .filter(|(_, f, fr)| {
            *f == from
                && eth::parse(fr).is_some_and(|e| {
                    e.ethertype == eth::TYPE_ARP
                        && arp::parse(e.payload).is_some_and(|p| p.op == arp::OP_REQUEST)
                })
        })
        .map(|(t, _, _)| *t)
        .collect()
}

#[test]
fn arp_resolution_caching_and_expiry() {
    let mut n = Net::new(2, 1);
    n.keep_log = true;
    let u = n.s(0).socket(Kind::Udp).unwrap();
    let r = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(r, sa(2, 53)).unwrap();
    let now = n.now;
    n.s(0).send_to(u, b"one", sa(2, 53), now).unwrap();
    n.s(0).send_to(u, b"two", sa(2, 53), now).unwrap();
    n.run_for(10 * common::MS);
    let mut buf = [0u8; 16];
    assert_eq!(n.s(1).recv_from(r, &mut buf).unwrap().0, 3);
    assert_eq!(n.s(1).recv_from(r, &mut buf).unwrap().0, 3);
    assert_eq!(
        arp_requests(&n.log, 0).len(),
        1,
        "one request for two packets"
    );
    // Cached: no new request.
    let now = n.now;
    n.s(0).send_to(u, b"three", sa(2, 53), now).unwrap();
    n.run_for(10 * common::MS);
    assert_eq!(arp_requests(&n.log, 0).len(), 1);
    // Expired after 60 s: resolved again.
    n.run_for(61 * S);
    let now = n.now;
    n.s(0).send_to(u, b"four", sa(2, 53), now).unwrap();
    n.run_for(10 * common::MS);
    assert_eq!(arp_requests(&n.log, 0).len(), 2);
    // Host 1 learned host 0 from its request (no request of its own needed to answer).
    assert_eq!(arp_requests(&n.log, 1).len(), 0);
}

#[test]
fn arp_failure_is_bounded_and_retried_later() {
    let mut n = Net::new(1, 2);
    n.keep_log = true;
    let u = n.s(0).socket(Kind::Udp).unwrap();
    let now = n.now;
    n.s(0).send_to(u, b"x", sa(77, 9), now).unwrap();
    n.run_for(10 * S);
    let reqs = arp_requests(&n.log, 0);
    assert_eq!(reqs.len(), 3, "three tries: {reqs:?}");
    assert_eq!(n.s(0).info().counters.arp_failures, 1);
    // No timers left: an idle stack sleeps.
    assert_eq!(n.s(0).next_deadline(), None);
    // A TCP connect to it fails as unreachable.
    let c = n.s(0).socket(Kind::Tcp).unwrap();
    let now = n.now;
    n.s(0).connect(c, sa(77, 80), now).unwrap();
    assert!(n.run_until(10 * S, |n| n.s(0).connect_status(c)
        != Err(Error::WouldBlock)));
    assert_eq!(n.s(0).connect_status(c), Err(Error::Unreachable));
}

#[test]
fn icmp_echo_via_ping_socket() {
    let mut n = Net::new(2, 3);
    let p = n.s(0).socket(Kind::Ping).unwrap();
    let mut req = vec![8u8, 0, 0, 0, 0, 0, 0, 7];
    req.extend_from_slice(b"payload!");
    let now = n.now;
    n.s(0).send_to(p, &req, sa(2, 0), now).unwrap();
    n.run_for(10 * common::MS);
    let mut buf = [0u8; 64];
    let (k, meta) = n.s(0).recv_from(p, &mut buf).unwrap();
    assert_eq!(k, 16);
    assert_eq!(buf[0], icmp::ECHO_REPLY);
    assert_eq!(&buf[6..8], &[0, 7]);
    assert_eq!(&buf[8..16], b"payload!");
    assert_eq!(meta.from.ip, IpAddr::V4(ip(2)));
    assert_eq!(meta.ttl, 64);
    assert_eq!(n.s(1).info().counters.icmp_echo_replies, 1);
    // Not an echo request: refused.
    assert_eq!(
        n.s(0).send_to(p, &[0u8; 8], sa(2, 0), now),
        Err(Error::Invalid)
    );
    assert_eq!(
        n.s(0).send_to(p, &[8u8; 4], sa(2, 0), now),
        Err(Error::Invalid)
    );
    // Loopback ping.
    n.s(0)
        .send_to(p, &req, SocketAddr::v4(Ipv4Addr::LOCALHOST, 0), now)
        .unwrap();
    n.pump();
    assert!(n.s(0).recv_from(p, &mut buf).is_ok());
    // Two ping sockets get their own replies.
    let p2 = n.s(0).socket(Kind::Ping).unwrap();
    let now = n.now;
    n.s(0).send_to(p2, &req, sa(2, 0), now).unwrap();
    n.run_for(10 * common::MS);
    assert!(n.s(0).recv_from(p2, &mut buf).is_ok());
    assert_eq!(n.s(0).recv_from(p, &mut buf).err(), Some(Error::WouldBlock));
}

#[test]
fn udp_roundtrip_connected_and_port_unreachable() {
    let mut n = Net::new(2, 4);
    let a = n.s(0).socket(Kind::Udp).unwrap();
    let b = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(b, sa(2, 7)).unwrap();
    let now = n.now;
    n.s(0).connect(a, sa(2, 7), now).unwrap();
    n.s(0).send(a, b"ping", now).unwrap();
    n.run_for(10 * common::MS);
    let mut buf = [0u8; 64];
    let (k, m) = n.s(1).recv_from(b, &mut buf).unwrap();
    assert_eq!(&buf[..k], b"ping");
    let now = n.now;
    n.s(1).send_to(b, b"pong", m.from, now).unwrap();
    n.run_for(10 * common::MS);
    assert_eq!(n.s(0).recv(a, &mut buf), Ok(4));
    // Truncation is reported.
    let now = n.now;
    n.s(1).send_to(b, &[1u8; 40], m.from, now).unwrap();
    n.run_for(10 * common::MS);
    let (k, m2) = n.s(0).recv_from(a, &mut buf[..10]).unwrap();
    assert!(k == 10 && m2.truncated && m2.len == 40);
    // Too big for the MTU (no fragmentation).
    assert_eq!(n.s(0).send(a, &[0u8; 1473], now), Err(Error::TooBig));
    assert_eq!(n.s(0).send(a, &[0u8; 1472], now), Ok(1472));
    // Port unreachable comes back as an error on the connected socket.
    let c = n.s(0).socket(Kind::Udp).unwrap();
    n.s(0).connect(c, sa(2, 9999), now).unwrap();
    n.s(0).send(c, b"x", now).unwrap();
    n.run_for(10 * common::MS);
    assert!(n.s(0).readiness(c).readable);
    assert_eq!(n.s(0).recv(c, &mut buf), Err(Error::Refused));
    assert_eq!(n.s(1).info().counters.udp_no_port, 1);
    // Bound port conflicts.
    let d = n.s(1).socket(Kind::Udp).unwrap();
    assert_eq!(n.s(1).bind(d, sa(2, 7)), Err(Error::AddrInUse));
    n.s(1).close(b, now);
    assert_eq!(n.s(1).bind(d, sa(2, 7)), Ok(()));
}

#[test]
fn udp_receive_queue_is_bounded() {
    let mut n = Net::with(2, 5, |_, c| c.udp_rx_buf = 4096);
    let a = n.s(0).socket(Kind::Udp).unwrap();
    let b = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(b, sa(2, 7)).unwrap();
    for _ in 0..50 {
        let now = n.now;
        n.s(0).send_to(a, &[0u8; 1000], sa(2, 7), now).unwrap();
        n.run_for(common::MS);
    }
    let si = n.s(1).socket_info(b).unwrap();
    assert!(si.recv_queued <= 4096);
    assert!(n.s(1).info().counters.rx_dropped >= 40);
    assert!(n.s(1).buffer_bytes() <= 4096);
}

#[test]
fn routing_and_errors_without_interface() {
    let mut s = Stack::new(Config::default(), &common::seed(1), 0);
    let u = s.socket(Kind::Udp).unwrap();
    assert_eq!(s.send_to(u, b"x", sa(2, 7), 0), Err(Error::NetDown));
    let t = s.socket(Kind::Tcp).unwrap();
    assert_eq!(s.connect(t, sa(2, 80), 0), Err(Error::NetDown));
    // Loopback works without a NIC.
    let r = s.socket(Kind::Udp).unwrap();
    s.bind(r, SocketAddr::v4(Ipv4Addr::LOCALHOST, 5)).unwrap();
    s.send_to(u, b"hi", SocketAddr::v4(Ipv4Addr::LOCALHOST, 5), 0)
        .unwrap();
    s.process(&mut NoLink, 0);
    let mut b = [0u8; 4];
    let (k, m) = s.recv_from(r, &mut b).unwrap();
    assert_eq!(k, 2);
    assert_eq!(m.from.ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(s.next_deadline(), None);
    // Off-link destination without a gateway.
    let mut n = Net::new(1, 6);
    n.s(0)
        .configure_static(Some((ip(1), 24)), None, &[])
        .unwrap();
    let u = n.s(0).socket(Kind::Udp).unwrap();
    let now = n.now;
    assert_eq!(
        n.s(0)
            .send_to(u, b"x", SocketAddr::v4(Ipv4Addr::new(8, 8, 8, 8), 53), now),
        Err(Error::Unreachable)
    );
    // Bad configurations are refused.
    assert_eq!(
        n.s(0)
            .configure_static(Some((Ipv4Addr::BROADCAST, 24)), None, &[]),
        Err(Error::Invalid)
    );
    assert_eq!(
        n.s(0).configure_static(Some((ip(1), 33)), None, &[]),
        Err(Error::Invalid)
    );
}

#[test]
fn gateway_route_uses_router_mac() {
    let mut n = Net::new(2, 7);
    // Host 1 plays the router 10.0.0.2 for host 0.
    n.s(0)
        .configure_static(Some((ip(1), 24)), Some(ip(2)), &[])
        .unwrap();
    n.keep_log = true;
    let u = n.s(0).socket(Kind::Udp).unwrap();
    let now = n.now;
    n.s(0)
        .send_to(
            u,
            b"far",
            SocketAddr::v4(Ipv4Addr::new(93, 184, 216, 34), 80),
            now,
        )
        .unwrap();
    n.run_for(10 * common::MS);
    let sent: Vec<&Vec<u8>> = n
        .log
        .iter()
        .filter(|(_, f, fr)| {
            *f == 0 && eth::parse(fr).is_some_and(|e| e.ethertype == eth::TYPE_IPV4)
        })
        .map(|(_, _, fr)| fr)
        .collect();
    assert_eq!(sent.len(), 1);
    let e = eth::parse(sent[0]).unwrap();
    assert_eq!(e.dst, mac(2));
    let (h, p) = ipv4::parse(e.payload).unwrap();
    assert_eq!(h.dst, Ipv4Addr::new(93, 184, 216, 34));
    let d = udp::parse(p, h.src, h.dst).unwrap();
    assert_eq!(d.payload, b"far");
}

#[test]
fn readiness_events_reported_once() {
    let mut n = Net::new(2, 8);
    let a = n.s(0).socket(Kind::Udp).unwrap();
    let b = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(b, sa(2, 7)).unwrap();
    let mut ev = Vec::new();
    n.s(1).take_events(&mut ev);
    ev.clear();
    let now = n.now;
    n.s(0).send_to(a, b"1", sa(2, 7), now).unwrap();
    n.run_for(10 * common::MS);
    n.s(1).take_events(&mut ev);
    assert!(ev.iter().any(|(id, r)| *id == b && r.readable), "{ev:?}");
    ev.clear();
    n.s(1).take_events(&mut ev);
    assert!(ev.is_empty());
}

/// The calls the kernel uses to avoid large allocations: a datagram handed over whole, the
/// datagram limit checked before buffering, socket lists and readiness events in batches.
#[test]
fn batched_and_allocation_free_calls() {
    let mut n = Net::new(1, 31);
    let lo = |p| SocketAddr::v4(Ipv4Addr::LOCALHOST, p);
    let u = n.s(0).socket(Kind::Udp).unwrap();
    let v = n.s(0).socket(Kind::Udp).unwrap();
    n.s(0).bind(v, lo(53)).unwrap();
    assert_eq!(n.s(0).datagram_limit(u, Some(lo(53))), Ok(16384 - 28));
    assert_eq!(n.s(0).datagram_limit(u, Some(sa(2, 53))), Ok(1500 - 28));
    assert_eq!(n.s(0).datagram_limit(u, None), Err(Error::NotConnected));
    let big = pattern(16384 - 28, 3);
    let now = n.now;
    assert_eq!(n.s(0).send_to(u, &big, lo(53), now), Ok(big.len()));
    assert_eq!(
        n.s(0).send_to(u, &[0; 16384 - 27], lo(53), now),
        Err(Error::TooBig)
    );
    n.pump();
    let (d, m) = n.s(0).recv_datagram(v).unwrap();
    same(&d, &big);
    assert_eq!(
        (m.len, m.from.ip),
        (big.len(), IpAddr::V4(Ipv4Addr::LOCALHOST))
    );
    assert_eq!(n.s(0).recv_datagram(v).err(), Some(Error::WouldBlock));
    // Socket lists in batches of 3: all of them, each once.
    let more: Vec<SocketId> = (0..7).map(|_| n.s(0).socket(Kind::Udp).unwrap()).collect();
    let (mut from, mut seen) = (Some(0), Vec::new());
    while let Some(f) = from {
        let mut b = Vec::new();
        from = n.s(0).sockets_from(f, 3, &mut b);
        assert!(b.len() <= 3);
        seen.extend(b.iter().map(|s| s.id));
    }
    let mut all = Vec::new();
    n.s(0).sockets(&mut all);
    assert_eq!(seen, all.iter().map(|s| s.id).collect::<Vec<_>>());
    assert_eq!(seen.len(), 9);
    // Readiness events in batches no larger than the room given.
    let mut ev = Vec::new();
    n.s(0).take_events(&mut ev);
    for &s in &more {
        n.s(0).close(s, now);
    }
    let w: Vec<SocketId> = (0..5).map(|_| n.s(0).socket(Kind::Udp).unwrap()).collect();
    let mut ev = Vec::with_capacity(2);
    let mut got = Vec::new();
    loop {
        let more = n.s(0).take_events_max(&mut ev, 8);
        assert!(ev.len() <= 2, "no growth: {}", ev.len());
        got.extend(ev.drain(..).map(|(id, _)| id));
        if !more {
            break;
        }
    }
    assert_eq!(got, w);
}

#[test]
fn interface_attached_after_creation() {
    // Host 0 starts loopback-only (a USB adapter that appears after boot), then gets its NIC.
    let mut n = Net::with(2, 11, |k, c| {
        if k == 0 {
            c.mac = None;
        }
    });
    assert!(!n.s(0).info().present);
    assert!(n.s(0).attach_interface(mac(1), 1500));
    assert!(!n.s(0).attach_interface(mac(9), 1500), "only once");
    let now = n.now;
    assert!(n.s(0).info().present);
    assert!(!n.s(0).info().link_up, "carrier comes from the device");
    n.s(0).set_link(true, now);
    n.s(0)
        .configure_static(Some((ip(1), 24)), Some(ip(254)), &[])
        .unwrap();
    let a = n.s(0).socket(Kind::Udp).unwrap();
    let b = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(b, sa(2, 7)).unwrap();
    n.s(0).connect(a, sa(2, 7), now).unwrap();
    n.s(0).send(a, b"late", now).unwrap();
    n.run_for(10 * common::MS);
    let mut buf = [0u8; 16];
    let (k, _) = n.s(1).recv_from(b, &mut buf).unwrap();
    assert_eq!(&buf[..k], b"late");
}

#[test]
fn interface_replaced() {
    // Host 0 moves to another interface (Ethernet lost its link, WiFi has one): its address and
    // gateway go, it works again once configured on the new one. (The harness delivers by each
    // host's original MAC, so the new interface keeps it.)
    let mut n = Net::new(2, 12);
    let now = n.now;
    n.s(0)
        .configure_static(Some((ip(1), 24)), Some(ip(254)), &[])
        .unwrap();
    n.s(0).replace_interface(mac(1), 1400);
    let i = n.s(0).info();
    assert!(i.present && !i.link_up);
    assert_eq!(i.addr, None);
    assert_eq!(i.gateway, None);
    n.s(0).set_link(true, now);
    n.s(0)
        .configure_static(Some((ip(1), 24)), Some(ip(254)), &[])
        .unwrap();
    let a = n.s(0).socket(Kind::Udp).unwrap();
    let b = n.s(1).socket(Kind::Udp).unwrap();
    n.s(1).bind(b, sa(2, 7)).unwrap();
    n.s(0).connect(a, sa(2, 7), now).unwrap();
    n.s(0).send(a, b"moved", now).unwrap();
    n.run_for(10 * common::MS);
    let mut buf = [0u8; 16];
    let (k, _) = n.s(1).recv_from(b, &mut buf).unwrap();
    assert_eq!(&buf[..k], b"moved");
}

/// Ordinary LAN traffic that is not ours (another host's unicast, IPv6, IPv4 multicast) is
/// counted as ignored, not as dropped: `dropped` stays a count of losses.
#[test]
fn traffic_not_for_us_is_ignored_not_dropped() {
    let mut s = Stack::new(Config::default(), &common::seed(3), 0);
    let me = MacAddr([2, 0, 0, 0, 0, 1]);
    assert!(s.attach_interface(me, 1500));
    s.configure_static(Some((ip(1), 24)), None, &[]).unwrap();
    let frame = |dst: [u8; 6], ethertype: u16, payload: &[u8]| {
        let mut f = Vec::new();
        f.extend_from_slice(&dst);
        f.extend_from_slice(&[2, 0, 0, 0, 0, 9]);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(payload);
        f.resize(f.len().max(60), 0);
        f
    };
    // Another host's unicast; an IPv6 multicast (neighbour discovery's kind).
    s.ingest(&frame([2, 0, 0, 0, 0, 7], 0x0800, &[0x45; 40]), 0);
    s.ingest(&frame([0x33, 0x33, 0, 0, 0, 1], 0x86dd, &[0x60; 40]), 0);
    // An IPv6 frame broadcast, then an IPv4 UDP datagram to 239.255.255.250 (SSDP), broadcast.
    s.ingest(&frame([0xff; 6], 0x86dd, &[0x60; 40]), 0);
    let mut ip4 = vec![
        0x45, 0, 0, 28, 0, 0, 0, 0, 64, 17, 0, 0, 10, 0, 0, 9, 239, 255, 255, 250,
    ];
    let sum = !ipv4_checksum(&ip4);
    ip4[10..12].copy_from_slice(&sum.to_be_bytes());
    ip4.extend_from_slice(&[0x07, 0x6c, 0x07, 0x6c, 0, 8, 0, 0]);
    s.ingest(&frame([0xff; 6], 0x0800, &ip4), 0);
    let c = s.info().counters;
    assert_eq!(c.rx_ignored, 4, "{c:?}");
    assert_eq!(c.rx_dropped, 0, "{c:?}");
}

fn ipv4_checksum(h: &[u8]) -> u16 {
    let mut sum = 0u32;
    for w in h.chunks(2) {
        sum += u32::from(u16::from_be_bytes([w[0], *w.get(1).unwrap_or(&0)]));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// An IPv4 fragment of a UDP datagram from 10.0.0.9 (a camera's 2.7 KB discovery answer).
fn fragment(to: u8, id: u16, offset: usize, more: bool, piece: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; eth::HEADER_LEN + ipv4::HEADER_LEN + piece.len()];
    f[eth::HEADER_LEN + ipv4::HEADER_LEN..].copy_from_slice(piece);
    let o = eth::HEADER_LEN;
    ipv4::emit(&mut f[o..], ip(9), ip(to), ipv4::PROTO_UDP, 64, id, piece.len());
    // Our emitter sets DF; a fragment has MF and its offset instead (checksum redone).
    let frag = ((offset / 8) as u16) | if more { 0x2000 } else { 0 };
    f[o + 6..o + 8].copy_from_slice(&frag.to_be_bytes());
    f[o + 10..o + 12].copy_from_slice(&[0, 0]);
    let c = vibe_net::wire::checksum(&f[o..o + ipv4::HEADER_LEN]);
    f[o + 10..o + 12].copy_from_slice(&c.to_be_bytes());
    eth::emit(&mut f, mac(to), mac(9), eth::TYPE_IPV4);
    f
}

#[test]
fn fragmented_udp_is_put_back_together() {
    let mut n = Net::new(1, 6);
    let r = n.s(0).socket(Kind::Udp).unwrap();
    n.s(0).bind(r, sa(1, 3702)).unwrap();
    let body = pattern(2700 - udp::HEADER_LEN, 3);
    let mut dgram = vec![0u8; udp::HEADER_LEN + body.len()];
    dgram[udp::HEADER_LEN..].copy_from_slice(&body);
    udp::emit(&mut dgram, ip(9), ip(1), 3702, 3702, body.len());
    // Second piece first, then the first.
    n.inject(0, fragment(1, 77, 1480, false, &dgram[1480..]));
    n.inject(0, fragment(1, 77, 0, true, &dgram[..1480]));
    let mut buf = vec![0u8; 4096];
    let (k, m) = n.s(0).recv_from(r, &mut buf).unwrap();
    assert_eq!(&buf[..k], &body[..]);
    assert_eq!(m.from, sa(9, 3702));
    assert_eq!(n.s(0).info().counters.fragments_reassembled, 1);
    // A TCP fragment is still dropped.
    let mut t = fragment(1, 78, 0, true, &[0u8; 64]);
    t[eth::HEADER_LEN + 9] = ipv4::PROTO_TCP;
    let o = eth::HEADER_LEN;
    t[o + 10..o + 12].copy_from_slice(&[0, 0]);
    let c = vibe_net::wire::checksum(&t[o..o + ipv4::HEADER_LEN]);
    t[o + 10..o + 12].copy_from_slice(&c.to_be_bytes());
    n.inject(0, t);
    assert_eq!(n.s(0).info().counters.fragments_dropped, 1);
}
