//! Classic Bluetooth: HCI commands and events, L2CAP channels, SDP.

use alloc::vec;
use alloc::vec::Vec;

use crate::chan::{self, Channels, Ev, State};
use crate::classic::{self, SyncParams};
use crate::event::Event;
use crate::l2cap::{Acl, Reassembler};
use crate::sdp::{self, Elem, W};
use crate::BdAddr;

const PEER: BdAddr = BdAddr([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);

/// A tiny deterministic generator for the robustness runs.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = (self.next() as usize) % (max + 1);
        (0..n).map(|_| self.next() as u8).collect()
    }
}

// ---- HCI ------------------------------------------------------------------------------------

#[test]
fn commands_have_the_specification_layout() {
    let p = classic::create_connection(PEER, 1, 0x1234);
    assert_eq!(p[..6], PEER.0);
    assert_eq!(u16::from_le_bytes([p[6], p[7]]), 0xcc18);
    assert_eq!(p[8], 1);
    // Clock offset with its valid bit (15), role switch allowed.
    assert_eq!(u16::from_le_bytes([p[10], p[11]]), 0x9234);
    assert_eq!(p[12], 1);
    assert_eq!(
        classic::io_capability_reply(PEER)[6..],
        [classic::IO_NO_INPUT_NO_OUTPUT, 0, classic::AUTH_GENERAL_BONDING]
    );
    let k = [7u8; 16];
    let r = classic::link_key_reply(PEER, &k);
    assert_eq!((&r[..6], &r[6..]), (&PEER.0[..], &k[..]));
    assert_eq!(classic::set_encryption(0x0abc, true), [0xbc, 0x0a, 1]);
    assert_eq!(classic::disconnect(0x0040, 0x13), [0x40, 0x00, 0x13]);
    let s = classic::setup_sync(0x0041, &SyncParams::CVSD[0]);
    assert_eq!(s[..2], [0x41, 0x00]);
    assert_eq!(u32::from_le_bytes(s[2..6].try_into().unwrap()), 8000);
    assert_eq!(u16::from_le_bytes([s[12], s[13]]), classic::VOICE_CVSD_16BIT);
    let a = classic::accept_sync(PEER, &SyncParams::MSBC[0]);
    assert_eq!(u16::from_le_bytes([a[16], a[17]]), classic::VOICE_TRANSPARENT);
    // HFP 1.7's T2 as Linux asks for it: 2-EV3 only, 13 ms, retransmit for quality.
    assert_eq!(&a[14..], &[13, 0, 0x63, 0, 2, 0x80, 0x03]);
    assert_eq!(classic::bcm_sco_over_hci()[0], 1);
    // Opcodes: OGF in the top 6 bits.
    assert_eq!(classic::CREATE_CONNECTION, 0x0405);
    assert_eq!(classic::IO_CAPABILITY_REQUEST_REPLY, 0x042b);
    assert_eq!(classic::WRITE_SIMPLE_PAIRING_MODE, 0x0c56);
    assert_eq!(classic::BCM_WRITE_SCO_PCM_INT_PARAM, 0xfc1c);
}

#[test]
fn class_of_device_says_computer_with_audio() {
    let c = classic::CLASS_OF_DEVICE;
    let v = c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16;
    assert_eq!((v >> 8) & 0x1f, 1, "major class: computer");
    assert_ne!(v & 1 << 21, 0, "audio service");
    assert_eq!(crate::event::class_name(v), Some("computer"));
}

#[test]
fn events_parse_and_refuse_bad_lengths() {
    let mut cc = vec![0x00, 0x0b, 0x00];
    cc.extend_from_slice(&PEER.0);
    cc.extend_from_slice(&[classic::LINK_ACL, 0]);
    let c = classic::connection_complete(&cc).unwrap();
    assert_eq!((c.status, c.handle, c.addr, c.link, c.encrypted), (0, 0x0b, PEER, 1, false));
    assert!(classic::connection_complete(&cc[..10]).is_none());

    let mut req = PEER.0.to_vec();
    req.extend_from_slice(&[0x18, 0x04, 0x24, classic::LINK_ACL]);
    let (a, class, link) = classic::connection_request(&req).unwrap();
    assert_eq!((a, class, link), (PEER, 0x240418, 1));
    assert_eq!(crate::event::class_name(class), Some("audio/video"));

    let mut lk = PEER.0.to_vec();
    lk.extend_from_slice(&[0xaa; 16]);
    lk.push(classic::KEY_UNAUTHENTICATED_P192);
    assert_eq!(
        classic::link_key_notification(&lk),
        Some((PEER, [0xaa; 16], classic::KEY_UNAUTHENTICATED_P192))
    );
    let mut uc = PEER.0.to_vec();
    uc.extend_from_slice(&123456u32.to_le_bytes());
    assert_eq!(classic::user_confirmation(&uc), Some((PEER, 123456)));
    let mut spc = vec![0];
    spc.extend_from_slice(&PEER.0);
    assert_eq!(classic::simple_pairing_complete(&spc), Some((0, PEER)));

    // Synchronous Connection Complete: eSCO, 60-byte packets, transparent air mode.
    let mut sc = vec![0x00, 0x05, 0x01];
    sc.extend_from_slice(&PEER.0);
    sc.extend_from_slice(&[classic::LINK_ESCO, 12, 2, 60, 0, 60, 0, 3]);
    let s = classic::sync_complete(&sc).unwrap();
    assert_eq!((s.handle, s.link, s.rx_len, s.tx_len, s.air_mode), (0x105, 2, 60, 60, 3));
    assert!(classic::sync_complete(&sc[..16]).is_none());
}

#[test]
fn inquiry_results_carry_paging_details() {
    // Inquiry Result with RSSI: one response.
    let mut p = vec![1];
    p.extend_from_slice(&PEER.0);
    p.extend_from_slice(&[1, 0, 0x04, 0x04, 0x24, 0x34, 0x92, 0xc8]);
    let e = Event { code: crate::event::INQUIRY_RESULT_RSSI, params: &p };
    let d = e.discoveries().next().unwrap();
    assert_eq!(d.addr, PEER);
    assert_eq!(d.paging, Some((1, 0x1234)));
    assert_eq!(d.rssi, Some(-56));
    assert_eq!(d.kind(), Some("audio/video"));
}

#[test]
fn eir_carries_the_name_cut_at_a_character() {
    let e = classic::eir_name("vibeOS");
    assert_eq!(e[0], 0);
    assert_eq!(&e[1..10], &[7, crate::event::AD_NAME_COMPLETE, b'v', b'i', b'b', b'e', b'O', b'S', 0]);
    let long: alloc::string::String = core::iter::repeat_n('é', 200).collect();
    let e = classic::eir_name(&long);
    assert_eq!(e[2], crate::event::AD_NAME_SHORT);
    let n = e[1] as usize - 1;
    assert!(n <= 238 && n.is_multiple_of(2));
    assert!(core::str::from_utf8(&e[3..3 + n]).is_ok());
}

#[test]
fn sco_packets_round_trip() {
    let mut out = [0u8; 300];
    let n = classic::h4_sco(0x0105, &[1, 2, 3, 4], &mut out).unwrap();
    assert_eq!(&out[..n], &[crate::h4::SCO, 0x05, 0x01, 4, 1, 2, 3, 4]);
    let s = classic::Sco::parse(&out[1..n]).unwrap();
    assert_eq!((s.handle, s.status, s.data), (0x105, 0, &[1u8, 2, 3, 4][..]));
    assert!(classic::h4_sco(1, &[0; 256], &mut out).is_none());
    assert!(classic::Sco::parse(&[0x05, 0x01, 5, 1]).is_none());
}

// ---- L2CAP channels -------------------------------------------------------------------------

fn sig(code: u8, id: u8, d: &[u8]) -> Vec<u8> {
    chan::command(code, id, d)
}

fn w16(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

#[test]
fn we_open_a_channel() {
    let mut ch = Channels::new(672);
    let (local, req) = ch.open(chan::PSM_SDP);
    assert_eq!(req, sig(chan::CONNECTION_REQUEST, 1, &w16(&[1, local])));
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    // Success: we configure our side (MTU 672).
    let rsp = sig(chan::CONNECTION_RESPONSE, 1, &w16(&[0x0055, local, 0, 0]));
    ch.signal(&rsp, |_| false, &mut out, &mut ev);
    let mut conf = w16(&[0x0055, 0]);
    conf.extend_from_slice(&[1, 2, 0xa0, 0x02]);
    assert_eq!(out, vec![sig(chan::CONFIGURATION_REQUEST, 2, &conf)]);
    assert_eq!(ch.get(local).unwrap().state, State::Config);
    out.clear();
    // The peer configures its side (MTU 895) and answers ours.
    let mut theirs = w16(&[local, 0]);
    theirs.extend_from_slice(&[1, 2, 0x7f, 0x03]);
    let mut frame = sig(chan::CONFIGURATION_REQUEST, 7, &theirs);
    frame.extend(sig(chan::CONFIGURATION_RESPONSE, 2, &w16(&[local, 0, 0])));
    ch.signal(&frame, |_| false, &mut out, &mut ev);
    assert_eq!(out, vec![sig(chan::CONFIGURATION_RESPONSE, 7, &w16(&[0x0055, 0, 0]))]);
    assert_eq!(ev, vec![Ev::Opened { local, psm: chan::PSM_SDP }]);
    let c = ch.get(local).unwrap();
    assert_eq!((c.remote, c.out_mtu, c.state), (0x0055, 895, State::Open));
    assert_eq!(ch.by_psm(chan::PSM_SDP).map(|c| c.local), Some(local));
    // We close it.
    let d = ch.close(local).unwrap();
    assert_eq!(d, sig(chan::DISCONNECTION_REQUEST, 3, &w16(&[0x0055, local])));
    ev.clear();
    ch.signal(&sig(chan::DISCONNECTION_RESPONSE, 3, &w16(&[0x0055, local])), |_| false, &mut out, &mut ev);
    assert_eq!(ev, vec![Ev::Closed { local, psm: chan::PSM_SDP, refused: None }]);
    assert!(ch.get(local).is_none());
}

#[test]
fn the_peer_opens_a_channel() {
    let mut ch = Channels::new(672);
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let accept = |psm| psm == chan::PSM_AVDTP;
    ch.signal(&sig(chan::CONNECTION_REQUEST, 9, &w16(&[chan::PSM_AVDTP, 0x0070])), accept, &mut out, &mut ev);
    assert_eq!(out.len(), 2);
    let local = u16::from_le_bytes([out[0][4], out[0][5]]);
    assert_eq!(out[0], sig(chan::CONNECTION_RESPONSE, 9, &w16(&[local, 0x0070, 0, 0])));
    assert_eq!(out[1][0], chan::CONFIGURATION_REQUEST);
    let our_id = out[1][1];
    out.clear();
    ch.signal(&sig(chan::CONFIGURATION_RESPONSE, our_id, &w16(&[local, 0, 0])), accept, &mut out, &mut ev);
    assert!(ev.is_empty(), "only one side configured");
    ch.signal(&sig(chan::CONFIGURATION_REQUEST, 10, &w16(&[local, 0])), accept, &mut out, &mut ev);
    assert_eq!(ev, vec![Ev::Opened { local, psm: chan::PSM_AVDTP }]);
    assert!(!ch.get(local).unwrap().initiator);
    // The peer closes it.
    ev.clear();
    out.clear();
    ch.signal(&sig(chan::DISCONNECTION_REQUEST, 11, &w16(&[local, 0x0070])), accept, &mut out, &mut ev);
    assert_eq!(out, vec![sig(chan::DISCONNECTION_RESPONSE, 11, &w16(&[local, 0x0070]))]);
    assert_eq!(ev, vec![Ev::Closed { local, psm: chan::PSM_AVDTP, refused: None }]);
}

#[test]
fn refusals() {
    let mut ch = Channels::new(672);
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    // An unknown PSM.
    ch.signal(&sig(chan::CONNECTION_REQUEST, 1, &w16(&[0x1001, 0x0040])), |_| false, &mut out, &mut ev);
    assert_eq!(out, vec![sig(chan::CONNECTION_RESPONSE, 1, &w16(&[0, 0x0040, chan::CONN_PSM_NOT_SUPPORTED, 0]))]);
    // A refused connection of ours.
    out.clear();
    let (local, _) = ch.open(chan::PSM_AVDTP);
    ch.signal(&sig(chan::CONNECTION_RESPONSE, 1, &w16(&[0, local, chan::CONN_SECURITY_BLOCK, 0])), |_| false, &mut out, &mut ev);
    assert_eq!(ev, vec![Ev::Closed { local, psm: chan::PSM_AVDTP, refused: Some(chan::CONN_SECURITY_BLOCK) }]);
    // Enhanced retransmission mode is refused (basic mode only); an unknown non-hint option too.
    let mut ch = Channels::new(672);
    out.clear();
    ch.signal(&sig(chan::CONNECTION_REQUEST, 2, &w16(&[chan::PSM_SDP, 0x0041])), |_| true, &mut out, &mut ev);
    let local = u16::from_le_bytes([out[0][4], out[0][5]]);
    out.clear();
    let mut ertm = w16(&[local, 0]);
    ertm.extend_from_slice(&[4, 9, 3, 0, 0, 0, 0, 0, 0, 0, 0]);
    ch.signal(&sig(chan::CONFIGURATION_REQUEST, 3, &ertm), |_| true, &mut out, &mut ev);
    assert_eq!(u16::from_le_bytes([out[0][8], out[0][9]]), chan::CONF_UNACCEPTABLE);
    out.clear();
    let mut odd = w16(&[local, 0]);
    odd.extend_from_slice(&[0x07, 1, 0]);
    ch.signal(&sig(chan::CONFIGURATION_REQUEST, 4, &odd), |_| true, &mut out, &mut ev);
    assert_eq!(u16::from_le_bytes([out[0][8], out[0][9]]), chan::CONF_UNKNOWN_OPTIONS);
    // A hinted unknown option is fine.
    out.clear();
    let mut hint = w16(&[local, 0]);
    hint.extend_from_slice(&[0x87, 1, 0]);
    ch.signal(&sig(chan::CONFIGURATION_REQUEST, 5, &hint), |_| true, &mut out, &mut ev);
    assert_eq!(u16::from_le_bytes([out[0][8], out[0][9]]), chan::CONF_SUCCESS);
    // Configuring a channel that does not exist: command reject (invalid CID).
    out.clear();
    ch.signal(&sig(chan::CONFIGURATION_REQUEST, 6, &w16(&[0x0999, 0])), |_| true, &mut out, &mut ev);
    assert_eq!(out[0][0], chan::COMMAND_REJECT);
}

#[test]
fn information_and_echo() {
    let mut ch = Channels::new(672);
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let mut f = sig(chan::INFORMATION_REQUEST, 1, &w16(&[2]));
    f.extend(sig(chan::INFORMATION_REQUEST, 2, &w16(&[3])));
    f.extend(sig(chan::ECHO_REQUEST, 3, &[1, 2, 3]));
    ch.signal(&f, |_| false, &mut out, &mut ev);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0], sig(chan::INFORMATION_RESPONSE, 1, &[2, 0, 0, 0, 0x80, 0, 0, 0]));
    assert_eq!(out[1][..8], [chan::INFORMATION_RESPONSE, 2, 12, 0, 3, 0, 0, 0]);
    assert_eq!(out[2], sig(chan::ECHO_RESPONSE, 3, &[]));
}

#[test]
fn signaling_survives_garbage() {
    let mut r = Rng(0x1234_5678_9abc_def1);
    for _ in 0..20_000 {
        let mut ch = Channels::new(672);
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        let _ = ch.open(chan::PSM_SDP);
        for _ in 0..4 {
            let mut f = r.bytes(40);
            if f.len() >= 4 && r.next().is_multiple_of(2) {
                // Plausible codes and lengths, garbage inside.
                f[0] = (r.next() % 12) as u8;
                let len = (f.len() - 4) as u16;
                f[2..4].copy_from_slice(&len.to_le_bytes());
            }
            ch.signal(&f, |p| p % 2 == 1, &mut out, &mut ev);
        }
        ch.link_lost(&mut ev);
        assert_eq!(ch.iter().count(), 0);
    }
}

#[test]
fn fragments_reassemble() {
    let payload: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    let mut packets = Vec::new();
    assert!(chan::h4_fragments(0x002a, 0x0041, &payload, 300, |p| {
        packets.push(p.to_vec());
        true
    }));
    // 1004 bytes of L2CAP frame in 300-byte pieces.
    assert_eq!(packets.len(), 4);
    let mut r = Reassembler::new();
    let mut got = None;
    for p in &packets {
        assert_eq!(p[0], crate::h4::ACL);
        let a = Acl::parse(&p[1..]).unwrap();
        assert_eq!(a.handle, 0x002a);
        if let Some((cid, d)) = r.push(&a) {
            got = Some((cid, d.to_vec()));
        }
    }
    assert_eq!(got, Some((0x0041, payload)));
    // One that fits: a single start packet.
    let mut n = 0;
    chan::h4_fragments(1, 0x40, &[1, 2, 3], 1021, |p| {
        n += 1;
        assert_eq!(p[2] >> 4, crate::l2cap::PB_FIRST_FLUSHABLE as u8);
        true
    });
    assert_eq!(n, 1);
}

// ---- SDP ------------------------------------------------------------------------------------

#[test]
fn data_elements_round_trip() {
    let mut w = W::new();
    w.seq(|w| {
        w.u8(7).u16(0x1234).u32(0xdead_beef).uuid16(sdp::UUID_AUDIO_SINK).text("hi");
    });
    let (e, n) = sdp::parse(&w.0).unwrap();
    assert_eq!(n, w.0.len());
    let v: Vec<Elem<'_>> = e.items().collect();
    assert_eq!(
        v,
        vec![
            Elem::Uint(7),
            Elem::Uint(0x1234),
            Elem::Uint(0xdead_beef),
            Elem::Uuid(sdp::uuid16(sdp::UUID_AUDIO_SINK)),
            Elem::Text(b"hi"),
        ]
    );
    // A 128-bit form of a 16-bit UUID is the same UUID.
    let mut b = vec![0x1c];
    b.extend_from_slice(&sdp::uuid16(0x110b).to_be_bytes());
    assert_eq!(sdp::parse(&b).unwrap().0, Elem::Uuid(sdp::uuid16(0x110b)));
    assert_eq!(sdp::uuid16(0x110b), 0x0000_110b_0000_1000_8000_0080_5f9b_34fb);
    // Signed, nil, bool; truncated input refused.
    assert_eq!(sdp::parse(&[0x10, 0xff]).unwrap().0, Elem::Int(-1));
    assert_eq!(sdp::parse(&[0x00]).unwrap(), (Elem::Nil, 1));
    assert_eq!(sdp::parse(&[0x28, 1]).unwrap().0, Elem::Bool(true));
    assert!(sdp::parse(&[0x35, 5, 0x08]).is_none());
    assert!(sdp::parse(&[0x1a, 0, 0]).is_none());
}

fn server() -> sdp::Server {
    sdp::Server {
        records: vec![
            sdp::a2dp_source_record(0x0001_0001),
            sdp::hfp_ag_record(0x0001_0002, 2, 0x0001),
        ],
    }
}

/// Runs a whole search through the server, following continuations.
fn search(s: &sdp::Server, uuid: u16, max: u16, mtu: u16) -> (Vec<u8>, usize) {
    let (mut lists, mut cont, mut rounds) = (Vec::new(), Vec::new(), 0);
    loop {
        let req = sdp::search_attribute_request(rounds as u16, uuid, max, &cont);
        let rsp = s.respond(&req, mtu);
        assert!(rsp.len() <= mtu as usize, "{} > {}", rsp.len(), mtu);
        let (id, tid, p) = sdp::parse_pdu(&rsp).unwrap();
        assert_eq!((id, tid), (sdp::SEARCH_ATTRIBUTE_RESPONSE, rounds as u16));
        let (part, c) = sdp::search_attribute_response(p).unwrap();
        lists.extend_from_slice(part);
        rounds += 1;
        if c.is_empty() {
            return (lists, rounds);
        }
        cont = c.to_vec();
        assert!(rounds < 100);
    }
}

#[test]
fn our_server_answers_searches() {
    let s = server();
    let (lists, rounds) = search(&s, sdp::UUID_AUDIO_SOURCE, 0xffff, 672);
    assert_eq!(rounds, 1);
    let v = sdp::services(&lists);
    assert_eq!(
        v,
        vec![sdp::Service {
            class: sdp::uuid16(sdp::UUID_AUDIO_SOURCE),
            psm: Some(chan::PSM_AVDTP),
            rfcomm: None,
            version: Some(0x0103),
            features: Some(1),
        }]
    );
    let (lists, _) = search(&s, sdp::UUID_HANDSFREE_AG, 0xffff, 672);
    let v = sdp::services(&lists);
    assert_eq!(v.len(), 1);
    assert_eq!((v[0].rfcomm, v[0].version, v[0].psm), (Some(2), Some(0x0107), None));
    // L2CAP is in both records.
    let (lists, _) = search(&s, sdp::UUID_L2CAP, 0xffff, 672);
    assert_eq!(sdp::services(&lists).len(), 2);
    // Nothing for a sink.
    let (lists, _) = search(&s, sdp::UUID_AUDIO_SINK, 0xffff, 672);
    assert_eq!(lists, [0x35, 0]);
}

#[test]
fn continuation_gives_the_same_answer() {
    let s = server();
    let (whole, _) = search(&s, sdp::UUID_L2CAP, 0xffff, 672);
    let (pieces, rounds) = search(&s, sdp::UUID_L2CAP, 17, 672);
    assert!(rounds > 5);
    assert_eq!(pieces, whole);
    // A small MTU is respected too.
    let (small, _) = search(&s, sdp::UUID_L2CAP, 0xffff, 48);
    assert_eq!(small, whole);
    // A continuation state we never gave is refused.
    let req = sdp::search_attribute_request(9, sdp::UUID_L2CAP, 0xffff, &[0xff, 0xff]);
    let (id, _, _) = sdp::parse_pdu(&s.respond(&req, 672)).unwrap();
    assert_eq!(id, sdp::ERROR_RESPONSE);
}

#[test]
fn a_headsets_records_are_read() {
    // What a typical headset answers for "audio sink": AVDTP on PSM 25, A2DP 1.3, headphones.
    let mut w = W::new();
    w.seq(|w| {
        w.seq(|w| {
            w.u16(sdp::ATTR_RECORD_HANDLE).u32(0x0001_0003);
            w.u16(sdp::ATTR_SERVICE_CLASS_IDS).seq(|w| {
                w.uuid16(sdp::UUID_AUDIO_SINK);
            });
            w.u16(sdp::ATTR_PROTOCOLS).seq(|w| {
                w.seq(|w| {
                    w.uuid16(sdp::UUID_L2CAP).u16(25);
                })
                .seq(|w| {
                    w.uuid16(sdp::UUID_AVDTP).u16(0x0103);
                });
            });
            w.u16(sdp::ATTR_PROFILES).seq(|w| {
                w.seq(|w| {
                    w.uuid16(sdp::UUID_A2DP).u16(0x0103);
                });
            });
            w.u16(sdp::ATTR_SUPPORTED_FEATURES).u16(0x0002);
        });
    });
    let v = sdp::services(&w.0);
    assert_eq!(v[0].class, sdp::uuid16(sdp::UUID_AUDIO_SINK));
    assert_eq!((v[0].psm, v[0].version, v[0].features), (Some(25), Some(0x0103), Some(2)));
}

#[test]
fn sdp_survives_garbage() {
    let s = server();
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..50_000 {
        let b = r.bytes(64);
        let _ = sdp::parse(&b);
        let _ = sdp::services(&b);
        let rsp = s.respond(&b, 672);
        assert!(sdp::parse_pdu(&rsp).is_some());
        // Requests with a valid header and garbage parameters.
        let mut p = vec![sdp::SEARCH_ATTRIBUTE_REQUEST + (r.next() % 3) as u8 * 2 - 4 * (r.next() % 2) as u8, 0, 1];
        let body = r.bytes(40);
        p.extend_from_slice(&(body.len() as u16).to_be_bytes());
        p.extend_from_slice(&body);
        let _ = s.respond(&p, 672);
    }
}
