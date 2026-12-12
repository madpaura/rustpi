use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::auth::{self, Challenge, Credentials};
use crate::rtsp::{self, Client, Event, Item};
use crate::{base64, config, discovery, md5, rtp, sdp, sps};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
}

fn md5_hex(s: &[u8]) -> String {
    String::from_utf8(md5::hex(&md5::digest(&[s])).to_vec()).unwrap()
}

#[test]
fn md5_matches_rfc_1321() {
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
    assert_eq!(md5_hex(b"abcdefghijklmnopqrstuvwxyz"), "c3fcd3d76192e4007dfb496cca67e13b");
    let long = b"12345678901234567890123456789012345678901234567890123456789012345678901234567890";
    assert_eq!(md5_hex(long), "57edf4a22be3c955ac49da2e2107b67a");
    // Fed in odd pieces.
    let mut h = md5::Md5::new();
    for c in long.chunks(7) {
        h.update(c);
    }
    assert_eq!(md5::hex(&h.finish()), md5::hex(&md5::digest(&[long])));
}

#[test]
fn digest_login_matches_rfc_2617() {
    let c = auth::parse_challenge(
        r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#,
    )
    .unwrap();
    let cred = Credentials::new("Mufasa", b"Circle Of Life");
    let a = auth::answer(&c, &cred, "GET", "/dir/index.html", 1, "0a4f113b");
    assert!(a.contains(r#"response="6629fae49393a05397450978507c4ef1""#), "{a}");
    assert!(a.contains("nc=00000001") && a.contains(r#"opaque="5ccc069c403ebaf9f0171e9517f40e41""#));
    // TP-Link's pair: Digest is chosen over Basic; no qop.
    let tp = [
        auth::parse_challenge(r#"Basic realm="TP-Link IP-Camera""#).unwrap(),
        auth::parse_challenge(r#"Digest realm="TP-Link IP-Camera", nonce="f4866f2517c5d83e6671785cbf4152b5""#).unwrap(),
    ];
    let d = auth::choose(&tp).unwrap();
    assert!(matches!(d, Challenge::Digest { qop_auth: false, .. }));
    let a = auth::answer(d, &cred, "DESCRIBE", "rtsp://cam/stream2", 1, "x");
    // HA1 = MD5(user:realm:pass), HA2 = MD5(method:uri), response = MD5(HA1:nonce:HA2).
    let ha1 = md5_hex(b"Mufasa:TP-Link IP-Camera:Circle Of Life");
    let ha2 = md5_hex(b"DESCRIBE:rtsp://cam/stream2");
    let want = md5_hex(alloc::format!("{ha1}:f4866f2517c5d83e6671785cbf4152b5:{ha2}").as_bytes());
    assert!(a.contains(&alloc::format!(r#"response="{want}""#)), "{a}");
    assert!(!a.contains("qop"));
    // Basic only when it is all there is; unknown schemes ignored.
    assert_eq!(auth::answer(&Challenge::Basic, &Credentials::new("a", b"b"), "X", "u", 1, ""), "Basic YTpi");
    assert!(auth::parse_challenge("Negotiate abc").is_none());
    assert!(auth::parse_challenge(r#"Digest realm="r", nonce="n", algorithm=SHA-256"#).is_none());
}

#[test]
fn base64_both_ways() {
    assert_eq!(base64::decode(b"Z0IAKeKQFAe2AtwEBAaQeJEV").unwrap(), hex("67420029e2901407b602dc04040690789115"));
    for n in 0..20 {
        let d: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
        assert_eq!(base64::decode(&base64::encode(&d)).unwrap(), d);
    }
    assert!(base64::decode(b"a").is_none());
    assert!(base64::decode(b"ab=c").is_none());
    assert!(base64::decode(b"ab!c").is_none());
}

#[test]
fn reads_responses_and_frames() {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nContent-Length: 4\r\n\r\nbody");
    buf.extend_from_slice(&[b'$', 0, 0, 3, 9, 8, 7]);
    let Ok(Item::Response(r, n)) = rtsp::read(&buf) else { panic!() };
    assert_eq!((r.status, r.cseq(), &r.body[..]), (200, Some(3), &b"body"[..]));
    let Ok(Item::Frame(ch, p, m)) = rtsp::read(&buf[n..]) else { panic!() };
    assert_eq!((ch, p, m), (0, &[9u8, 8, 7][..], 7));
    // Partial input waits for more, at every cut.
    for cut in 0..n {
        assert_eq!(rtsp::read(&buf[..cut]), Ok(Item::More), "cut {cut}");
    }
    assert_eq!(rtsp::read(&[b'$', 0, 0, 5, 1]), Ok(Item::More));
    // A request from the server is skipped whole; noise up to the next frame.
    let req = b"ANNOUNCE rtsp://x RTSP/1.0\r\nCSeq: 1\r\n\r\n";
    assert_eq!(rtsp::read(req), Ok(Item::Skip(req.len())));
    assert_eq!(rtsp::read(&[0xff, 0xfe, b'$', 0]), Ok(Item::Skip(2)));
    assert_eq!(rtsp::read(b"RTSP/1.0 200 OK\r\nContent-Length: 999999\r\n\r\n"), Err(rtsp::ReadError::TooLarge));
}

/// What a Tapo C510W says (its headers; the description shaped like its firmware's).
const TAPO_SDP: &str = "v=0\r\no=- 14665860 31787219 1 IN IP4 192.168.1.20\r\ns=Session streamed by \"TP-LINK RTSP Server\"\r\nt=0 0\r\na=smart_encoder:virtualIFrame=1\r\nm=video 0 RTP/AVP 96\r\nc=IN IP4 0.0.0.0\r\nb=AS:4096\r\na=range:npt=0-\r\na=control:track1\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1; profile-level-id=4D0029; sprop-parameter-sets=Z00AKZpkA8ARPyzUBAQFAAADA+gAAOpgBA==,aO48gA==\r\nm=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:track2\r\n";

fn resp(status: u16, cseq: u32, headers: &[(&str, &str)], body: &str) -> rtsp::Response {
    let mut h = vec![(String::from("CSeq"), alloc::format!("{cseq}"))];
    for (k, v) in headers {
        h.push((String::from(*k), String::from(*v)));
    }
    rtsp::Response { status, headers: h, body: body.as_bytes().to_vec() }
}

fn text(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap()
}

#[test]
fn client_logs_in_and_plays_the_video_track() {
    let mut c = Client::new("rtsp://192.168.1.20:554/stream2", Credentials::new("viewer", b"pw"), "c0ffee");
    let r = c.start();
    assert!(text(&r).starts_with("DESCRIBE rtsp://192.168.1.20:554/stream2 RTSP/1.0\r\nCSeq: 1\r\n"));
    assert!(!text(&r).contains("Authorization"));
    let challenge = [
        ("WWW-Authenticate", r#"Basic realm="TP-Link IP-Camera""#),
        ("WWW-Authenticate", r#"Digest realm="TP-Link IP-Camera", nonce="abc""#),
    ];
    let Ok(Event::Send(r)) = c.on_response(&resp(401, 1, &challenge, "")) else { panic!() };
    let t = text(&r);
    assert!(t.starts_with("DESCRIBE ") && t.contains("CSeq: 2") && t.contains("Authorization: Digest username=\"viewer\""), "{t}");
    assert!(!t.contains("pw"));
    let Ok(Event::Send(r)) = c.on_response(&resp(200, 2, &[("Content-Base", "rtsp://192.168.1.20:554/stream2/")], TAPO_SDP)) else {
        panic!()
    };
    let t = text(&r);
    assert!(t.starts_with("SETUP rtsp://192.168.1.20:554/stream2/track1 RTSP/1.0"), "{t}");
    assert!(t.contains("Transport: RTP/AVP/TCP;unicast;interleaved=0-1") && t.contains("Authorization: Digest"));
    assert_eq!(c.video().unwrap().payload, 96);
    assert_eq!(c.video().unwrap().parameter_sets().len(), 2);
    // A keep-alive's answer in between changes nothing.
    let _ = c.keepalive();
    let Ok(Event::Send(r)) = c.on_response(&resp(200, 3, &[("Session", "7f3a91;timeout=60"), ("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")], "")) else {
        panic!()
    };
    let t = text(&r);
    assert!(t.starts_with("PLAY rtsp://192.168.1.20:554/stream2/ RTSP/1.0") && t.contains("Session: 7f3a91\r\n"), "{t}");
    assert_eq!(c.timeout_s(), 60);
    assert_eq!(c.on_response(&resp(200, 4, &[], "")), Ok(Event::Nothing)); // the keep-alive's
    assert_eq!(c.on_response(&resp(200, 5, &[], "")), Ok(Event::Playing));
    assert!(c.playing());
    assert!(text(&c.keepalive()).starts_with("GET_PARAMETER "));
}

#[test]
fn client_reports_a_refused_login_and_failures() {
    let ch = [("WWW-Authenticate", r#"Digest realm="r", nonce="n1""#)];
    let mut c = Client::new("rtsp://h/s", Credentials::new("u", b"bad"), "c");
    c.start();
    assert!(matches!(c.on_response(&resp(401, 1, &ch, "")), Ok(Event::Send(_))));
    // A stale nonce is tried once more, then the refusal stands.
    assert!(matches!(c.on_response(&resp(401, 2, &ch, "")), Ok(Event::Send(_))));
    assert_eq!(c.on_response(&resp(401, 3, &ch, "")), Err(rtsp::Error::Unauthorized));
    let mut c = Client::new("rtsp://h/s", Credentials::new("u", b"p"), "c");
    c.start();
    assert_eq!(c.on_response(&resp(404, 1, &[], "")), Err(rtsp::Error::Status(404)));
    let mut c = Client::new("rtsp://h/s", Credentials::new("u", b"p"), "c");
    c.start();
    assert_eq!(c.on_response(&resp(200, 1, &[], "v=0\r\nm=audio 0 RTP/AVP 8\r\n")), Err(rtsp::Error::NoVideo));
}

#[test]
fn sdp_media_and_urls() {
    let s = sdp::parse(TAPO_SDP);
    assert_eq!(s.media.len(), 2);
    let v = &s.media[0];
    assert_eq!((v.kind.as_str(), v.payload, v.encoding.as_str(), v.clock_rate, v.control.as_str()), ("video", 96, "H264", 90000, "track1"));
    assert_eq!(v.fmtp("packetization-mode"), Some("1"));
    let ps = v.parameter_sets();
    assert_eq!((ps[0][0] & 31, ps[1][0] & 31), (7, 8));
    assert_eq!(s.media[1].encoding, "PCMA");
    assert_eq!(sdp::resolve("rtsp://h/s", "track1"), "rtsp://h/s/track1");
    assert_eq!(sdp::resolve("rtsp://h/s/", "track1"), "rtsp://h/s/track1");
    assert_eq!(sdp::resolve("rtsp://h/s", "rtsp://o/t"), "rtsp://o/t");
    assert_eq!(sdp::resolve("rtsp://h/s", "*"), "rtsp://h/s");
}

#[test]
fn sps_sizes() {
    let cases = [
        ("67640016acd940a02ff970110000030001000003001e0f162d96", (640, 368, 640, 360)),
        ("67640028acd940780227e5c044000003000400000300783c60c658", (1920, 1088, 1920, 1080)),
        ("67640032acd9402400a3b0110000030001000003001e0f183196", (2304, 1296, 2304, 1296)),
    ];
    for (h, (cw, ch, w, hh)) in cases {
        let i = sps::parse(&hex(h)).unwrap();
        assert_eq!((i.coded_width, i.coded_height, i.width, i.height), (cw, ch, w, hh), "{h}");
        assert_eq!(i.profile, 100);
    }
    // The description's SPS above (Main profile).
    let s = sdp::parse(TAPO_SDP);
    let i = sps::parse(&s.media[0].parameter_sets()[0]).unwrap();
    assert_eq!(i.profile, 77);
    assert!(sps::parse(&[0x68, 1, 2]).is_none());
    assert!(sps::parse(&[0x67, 100]).is_none());
}

fn packet(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x80, if marker { 0x80 | 96 } else { 96 }];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&[1, 2, 3, 4]);
    p.extend_from_slice(payload);
    p
}

const SPS: [u8; 4] = [0x67, 0x4d, 0, 0x29];
const PPS: [u8; 2] = [0x68, 0xee];

fn fu(nal: &[u8], parts: usize) -> Vec<Vec<u8>> {
    let body = &nal[1..];
    let n = body.len().div_ceil(parts);
    body.chunks(n)
        .enumerate()
        .map(|(i, c)| {
            let mut p = vec![(nal[0] & 0xe0) | 28, nal[0] & 31];
            if i == 0 {
                p[1] |= 0x80;
            }
            if (i + 1) * n >= body.len() {
                p[1] |= 0x40;
            }
            p.extend_from_slice(c);
            p
        })
        .collect()
}

fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&[0, 0, 0, 1]);
        v.extend_from_slice(n);
    }
    v
}

#[test]
fn h264_units_from_rtp() {
    let mut d = rtp::H264::new(96, &[SPS.to_vec(), PPS.to_vec()]);
    let idr: Vec<u8> = [0x65u8].into_iter().chain((0..300).map(|i| i as u8)).collect();
    let p_slice = [0x41u8, 9, 9, 9];
    // A P picture before any key frame is dropped.
    d.push(&packet(10, 1000, true, &p_slice));
    assert!(d.pop().is_none());
    // STAP-A with SPS+PPS, then the IDR in three fragments: one key unit.
    let mut stap = vec![24u8];
    for n in [&SPS[..], &PPS[..]] {
        stap.extend_from_slice(&(n.len() as u16).to_be_bytes());
        stap.extend_from_slice(n);
    }
    d.push(&packet(11, 4000, false, &stap));
    let frags = fu(&idr, 3);
    for (i, f) in frags.iter().enumerate() {
        d.push(&packet(12 + i as u16, 4000, i == 2, f));
    }
    let u = d.pop().unwrap();
    assert!(u.key);
    assert_eq!(u.data, annexb(&[&SPS, &PPS, &idr]));
    // A P picture whose marker is missing ends when the next timestamp starts.
    d.push(&packet(15, 7000, false, &p_slice));
    d.push(&packet(16, 10000, true, &p_slice));
    assert_eq!(d.pop().unwrap().data, annexb(&[&p_slice]));
    assert_eq!(d.pop().unwrap().timestamp, 10000);
    // A lost packet: that picture and the next P pictures are dropped until a key frame,
    // which gets the parameter sets put in front (none in-band).
    d.push(&packet(18, 13000, true, &p_slice));
    d.push(&packet(19, 16000, true, &p_slice));
    assert!(d.pop().is_none());
    for (i, f) in frags.iter().enumerate() {
        d.push(&packet(20 + i as u16, 19000, i == 2, f));
    }
    let u = d.pop().unwrap();
    assert!(u.key && u.data == annexb(&[&SPS, &PPS, &idr]));
    assert_eq!(d.stats.lost, 1);
    // A fragment whose start was lost breaks its picture.
    d.push(&packet(23, 22000, false, &frags[1]));
    d.push(&packet(24, 22000, true, &frags[2]));
    assert!(d.pop().is_none());
    // Duplicates and other payload types are ignored.
    let mut other = packet(25, 1, true, &p_slice);
    other[1] = 0x80 | 8;
    d.push(&other);
    assert!(d.pop().is_none());
}

#[test]
fn discovery_answers() {
    let p = discovery::probe("1234");
    assert!(text(&p).contains("uuid:1234") && text(&p).contains("NetworkVideoTransmitter"));
    let answer = r#"<?xml version="1.0"?><SOAP-ENV:Envelope><SOAP-ENV:Body><wsdd:ProbeMatches><wsdd:ProbeMatch><wsa:EndpointReference><wsa:Address>urn:uuid:x</wsa:Address></wsa:EndpointReference><wsdd:Types>dn:NetworkVideoTransmitter</wsdd:Types><wsdd:Scopes>onvif://www.onvif.org/name/C510W onvif://www.onvif.org/hardware/C510W onvif://www.onvif.org/name/Porch%20cam%0a</wsdd:Scopes><wsdd:XAddrs>http://192.168.1.20:2020/onvif/device_service</wsdd:XAddrs></wsdd:ProbeMatch></wsdd:ProbeMatches></SOAP-ENV:Body></SOAP-ENV:Envelope>"#;
    let f = discovery::parse(answer.as_bytes()).unwrap();
    assert_eq!(f.host, "192.168.1.20");
    assert_eq!(f.hardware, "C510W");
    assert_eq!(f.name, "Porch cam?");
    assert!(discovery::parse(b"<x>nothing</x>").is_none());
    let evil = answer.replace("192.168.1.20", "a;b");
    assert!(discovery::parse(evil.as_bytes()).is_none());
}

#[test]
fn camera_list_round_trip() {
    let text = "# x\n[camera 2]\nname = Porch\nhost = 192.168.1.20\nuser = viewer\n\n[camera 5]\nhost = cam-2.local\nport = 8554\nmain = live/main\nbogus = 1\n[camera 7]\nname = no host\n[camera 2]\n";
    let (cams, problems) = config::parse(text);
    assert_eq!(cams.len(), 2);
    assert_eq!(cams[0].url(false), "rtsp://192.168.1.20:554/stream2");
    assert_eq!(cams[1].url(true), "rtsp://cam-2.local:8554/live/main");
    assert_eq!(problems.iter().map(|p| p.line).collect::<Vec<_>>(), [11, 14]);
    let (again, p2) = config::parse(&config::write(&cams));
    assert_eq!(again, cams);
    assert!(p2.is_empty());
    assert_eq!(config::next_id(&cams), 1);
    assert_eq!(config::secret_name(5), "cctv-5");
    assert!(!config::valid_host("a b") && config::valid_host("192.168.1.20"));
}


#[test]
fn pbkdf2_matches_rfc_7914() {
    // RFC 7914 section 11: PBKDF2-HMAC-SHA256 ("passwd", "salt", 1) and ("Password", "NaCl", 80000).
    assert_eq!(crate::backup::pbkdf2_sha256(b"passwd", b"salt", 1)[..], hex("55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc")[..32]);
    assert_eq!(crate::backup::pbkdf2_sha256(b"Password", b"NaCl", 80000)[..], hex("4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56")[..32]);
}

#[test]
fn backups_open_only_with_their_passphrase() {
    use crate::backup;
    let (cams, _) = config::parse("[camera 1]\nname = Porch\nhost = 192.168.1.21\nuser = viewer\n[camera 2]\nname = Yard\nhost = 192.168.1.20\nuser = viewer\n");
    let secrets = vec![(1u32, b"pw-one".to_vec()), (2u32, b"pw-two".to_vec())];
    let file = backup::seal(&cams, &secrets, b"correct horse", [7; 16], [9; 12], 1000);
    assert!(file.starts_with(backup::MAGIC));
    // Nothing readable inside.
    assert!(!file.windows(6).any(|w| w == b"pw-one" || w == b"viewer" || w == b"Porch"));
    let c = backup::open(&file, b"correct horse").ok().unwrap();
    assert_eq!(c.cams, cams);
    assert_eq!(c.secrets, secrets);
    assert_eq!(backup::open(&file, b"wrong").err(), Some(backup::Error::Refused));
    // Every byte is protected: header (salt, nonce, work factor) and body.
    for i in [9, 20, 30, 45, file.len() - 1] {
        let mut f = file.clone();
        f[i] ^= 1;
        assert!(backup::open(&f, b"correct horse").is_err(), "byte {i}");
    }
    assert_eq!(backup::open(b"hello", b"x").err(), Some(backup::Error::NotABackup));
    let mut huge = file.clone();
    huge[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(backup::open(&huge, b"correct horse").err(), Some(backup::Error::NotABackup));
}

fn sha1_hex(parts: &[&[u8]]) -> String {
    crate::sha1::digest(parts).iter().map(|b| alloc::format!("{b:02x}")).collect()
}

#[test]
fn sha1_matches_fips_180() {
    assert_eq!(sha1_hex(&[b"abc"]), "a9993e364706816aba3e25717850c26c9cd0d89d");
    assert_eq!(sha1_hex(&[b""]), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    assert_eq!(sha1_hex(&[b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"]), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    let a = std::vec![b'a'; 1_000_000];
    assert_eq!(sha1_hex(&[&a]), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
    assert_eq!(sha1_hex(&[b"ab", b"c"]), sha1_hex(&[b"abc"]));
}

#[test]
fn onvif_login_requests_and_answers() {
    use crate::onvif;
    // The digest is base64(SHA1(nonce + created + password)), the nonce base64 too.
    let nonce = [1u8; 16];
    let h = onvif::security("viewer", b"pw", &nonce, "2026-12-12T10:00:00Z");
    let want = crate::base64::encode(&crate::sha1::digest(&[&nonce, b"2026-12-12T10:00:00Z", b"pw"]));
    assert!(h.contains(core::str::from_utf8(&want).unwrap()));
    assert!(h.contains("<Username>viewer</Username>") && !h.contains(">pw<"));
    assert!(onvif::security("a<b", b"x", &nonce, "t").contains("<Username>a&lt;b</Username>"));
    let m = onvif::body::continuous_move("prof\"1", 2.0, -0.5, 10);
    assert!(m.contains(r#"x="1.00" y="-0.50""#) && m.contains("prof&quot;1") && m.contains("PT10S"));
    let sp = onvif::body::set_preset("p", "Yard & road");
    assert!(sp.contains("<SetPreset") && sp.contains("<PresetName>Yard &amp; road</PresetName>"));
    assert!(onvif::body::remove_preset("p", "3").contains("<PresetToken>3</PresetToken>"));
    let req = onvif::http_post("192.168.1.20", 2020, &onvif::envelope(&h, &onvif::body::stop("p")));
    let t = core::str::from_utf8(&req).unwrap();
    assert!(t.starts_with("POST /onvif/service HTTP/1.1\r\n") && t.contains("Content-Type: application/soap+xml"));
    // Answers, shaped like a Tapo camera's.
    let profiles = r#"<env:Body><trt:GetProfilesResponse><trt:Profiles fixed="true" token="profile_1"><tt:Name>mainStream</tt:Name><tt:PTZConfiguration token="PTZConf"/></trt:Profiles><trt:Profiles fixed="true" token="profile_2"><tt:Name>minorStream</tt:Name></trt:Profiles></trt:GetProfilesResponse></env:Body>"#;
    assert_eq!(onvif::profiles(profiles), ["profile_1", "profile_2"]);
    let presets = r#"<tptz:GetPresetsResponse><tptz:Preset token="1"><tt:Name>Door</tt:Name></tptz:Preset><tptz:Preset token="2"/></tptz:GetPresetsResponse>"#;
    assert_eq!(
        onvif::presets(presets),
        [onvif::Preset { token: "1".into(), name: "Door".into() }, onvif::Preset { token: "2".into(), name: "2".into() }]
    );
    let fault = r#"<env:Fault><env:Code><env:Value>env:Sender</env:Value><env:Subcode><env:Value>ter:NotAuthorized</env:Value></env:Subcode></env:Code><env:Reason><env:Text xml:lang="en">Sender not Authorized</env:Text></env:Reason></env:Fault>"#;
    assert_eq!(onvif::fault(fault).as_deref(), Some("Sender not Authorized"));
    assert_eq!(onvif::fault(profiles), None);
    // HTTP: by length, or to the close.
    let r = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcde";
    assert_eq!(onvif::http_response(r, false), Some((200, &b"abc"[..])));
    assert_eq!(onvif::http_response(b"HTTP/1.1 400 Bad\r\n\r\nxy", false), None);
    assert_eq!(onvif::http_response(b"HTTP/1.1 400 Bad\r\n\r\nxy", true), Some((400, &b"xy"[..])));
}

#[test]
fn g711_known_values() {
    use crate::g711::{alaw, ulaw};
    assert_eq!((alaw(0xD5), alaw(0x55), alaw(0xAA), alaw(0x2A)), (8, -8, 32256, -32256));
    assert_eq!((ulaw(0xFF), ulaw(0x80), ulaw(0x00)), (0, 32124, -32124));
    // Monotonic within a sign: louder codes, larger values.
    for b in 0x80..0xFFu8 {
        assert!(ulaw(b) >= ulaw(b + 1), "{b:#x}");
    }
}

#[test]
fn prefs_round_trip_and_autostart() {
    use crate::prefs;
    let p = prefs::Prefs { view: Some(2), speed: 70, panel: false, panel_at: Some((640, 300)), sound: true, kiosk: true };
    assert_eq!(prefs::parse(&prefs::write(&p)), p);
    assert_eq!(prefs::parse("speed = 5000\nview = grid\njunk\n"), prefs::Prefs::default());
    let a = prefs::autostart("/bin/clock\n/bin/cctv\n", false);
    assert_eq!(a, "/bin/clock\n");
    assert_eq!(prefs::autostart(&a, true), "/bin/clock\n/bin/cctv\n");
    assert_eq!(prefs::autostart(&prefs::autostart(&a, true), true), "/bin/clock\n/bin/cctv\n");
}

#[test]
fn client_sets_up_sound_when_asked() {
    let mut c = Client::new("rtsp://h/s", Credentials::new("u", b"p"), "c").with_audio();
    c.start();
    let Ok(Event::Send(r)) = c.on_response(&resp(200, 1, &[("Content-Base", "rtsp://h/s/")], TAPO_SDP)) else { panic!() };
    assert!(text(&r).starts_with("SETUP rtsp://h/s/track1 "));
    let Ok(Event::Send(r)) = c.on_response(&resp(200, 2, &[("Session", "9;timeout=60")], "")) else { panic!() };
    let t = text(&r);
    assert!(t.starts_with("SETUP rtsp://h/s/track2 ") && t.contains("interleaved=2-3") && t.contains("Session: 9"), "{t}");
    let Ok(Event::Send(r)) = c.on_response(&resp(200, 3, &[("Session", "9")], "")) else { panic!() };
    assert!(text(&r).starts_with("PLAY "));
    assert_eq!(c.audio().map(|m| m.encoding.as_str()), Some("PCMA"));
    assert_eq!(c.on_response(&resp(200, 4, &[], "")), Ok(Event::Playing));
}

#[test]
fn onvif_events_and_urls() {
    use crate::onvif;
    let sub = r#"<tev:CreatePullPointSubscriptionResponse><tev:SubscriptionReference><wsa5:Address>http://192.168.1.20:1024/event-0_1024</wsa5:Address></tev:SubscriptionReference></tev:CreatePullPointSubscriptionResponse>"#;
    let a = onvif::subscription_address(sub).unwrap();
    assert_eq!(onvif::split_url(&a), Some(("192.168.1.20".into(), 1024, "/event-0_1024".into())));
    assert_eq!(onvif::split_url("http://cam/x"), Some(("cam".into(), 80, "/x".into())));
    assert!(onvif::split_url("https://cam/x").is_none() && onvif::split_url("http://a b/").is_none());
    let msg = |v: &str| alloc::format!(r#"<tev:PullMessagesResponse><wsnt:NotificationMessage><wsnt:Topic Dialect="x">tns1:RuleEngine/CellMotionDetector/Motion</wsnt:Topic><wsnt:Message><tt:Message><tt:Data><tt:SimpleItem Name="IsMotion" Value="{v}"/></tt:Data></tt:Message></wsnt:Message></wsnt:NotificationMessage></tev:PullMessagesResponse>"#);
    assert_eq!(onvif::motion(&msg("true")), Some(true));
    assert_eq!(onvif::motion(&msg("false")), Some(false));
    assert_eq!(onvif::motion("<tev:PullMessagesResponse/>"), None);
    let h = onvif::security_with("u", b"p", &[0; 16], "t", &onvif::addressing(onvif::PULL_ACTION, &a));
    assert!(h.contains("<a:To xmlns:a=\"http://www.w3.org/2005/08/addressing\">http://192.168.1.20:1024/event-0_1024</a:To>") && h.ends_with("</s:Header>"));
    assert!(onvif::body::relative_move("p", 0.25, -2.0).contains(r#"x="0.250" y="-1.000""#));
    assert!(onvif::body::create_pull_point(10).contains("PT10M") && onvif::body::pull_messages(5, 10).contains("PT5S"));
}
