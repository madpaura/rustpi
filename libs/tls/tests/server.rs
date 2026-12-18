//! The TLS 1.3 server: against this crate's client in memory (every suite, the
//! HelloRetryRequest path, data both ways, key updates, closure, refusals, garbage), and
//! against OpenSSL's `s_client` over TCP (`--ignored`; needs OpenSSL 3+ on the host).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use vibe_crypto::{ed25519, p256};
use vibe_crypto::rand::Csprng;
use vibe_tls::roots::RootStore;
use vibe_tls::{CipherSuite, Client, Config, Error, Server, ServerConfig, SigningKey, self_signed};

/// 2030-01-01: after the certificates' start.
const NOW: u64 = 1_893_456_000;
const HOST: &str = "rustpi.local";

fn rng(seed: u8) -> Csprng {
    Csprng::new(&[seed; 32])
}

/// A server configuration with a fresh self-signed Ed25519 certificate, and a client
/// configuration that pins it.
fn pair(seed: u8) -> (Arc<ServerConfig>, Config, Vec<u8>) {
    pair_at(seed, NOW - 3600)
}

fn pair_at(seed: u8, now: u64) -> (Arc<ServerConfig>, Config, Vec<u8>) {
    // Odd seeds: P-256 (Windows' kind); even: Ed25519.
    let key = if seed % 2 == 1 {
        SigningKey::EcdsaP256(p256::SigningKey::generate(&mut rng(seed)))
    } else {
        SigningKey::Ed25519(ed25519::SigningKey::from_seed(&[seed; 32]))
    };
    let cert = self_signed(&key, HOST, now, &mut rng(seed));
    let mut roots = RootStore::new();
    roots.add_der(cert.clone()).expect("our certificate parses");
    let s = Arc::new(ServerConfig::new(vec![cert.clone()], key));
    (s, Config::new(Arc::new(roots)), cert)
}

/// Moves bytes both ways until neither side has anything to send.
fn pump(c: &mut Client, s: &mut Server) -> Result<(), Error> {
    for _ in 0..64 {
        let mut moved = false;
        let out = c.output().to_vec();
        if !out.is_empty() {
            let mut at = 0;
            while at < out.len() {
                let space = s.input_space();
                let n = space.len().min(out.len() - at);
                if n == 0 {
                    break;
                }
                space[..n].copy_from_slice(&out[at..at + n]);
                s.input_filled(n)?;
                at += n;
            }
            c.consume_output(at);
            moved |= at > 0;
        }
        let out = s.output().to_vec();
        if !out.is_empty() {
            let mut at = 0;
            while at < out.len() {
                let space = c.input_space();
                let n = space.len().min(out.len() - at);
                if n == 0 {
                    break;
                }
                space[..n].copy_from_slice(&out[at..at + n]);
                c.input_filled(n)?;
                at += n;
            }
            s.consume_output(at);
            moved |= at > 0;
        }
        if !moved {
            return Ok(());
        }
    }
    panic!("no end to the exchange");
}

fn read_all_server(s: &mut Server) -> Vec<u8> {
    let mut v = Vec::new();
    let mut b = [0u8; 4096];
    loop {
        let n = s.read(&mut b).unwrap();
        if n == 0 {
            return v;
        }
        v.extend_from_slice(&b[..n]);
    }
}

fn read_all_client(c: &mut Client) -> Vec<u8> {
    let mut v = Vec::new();
    let mut b = [0u8; 4096];
    loop {
        let n = c.read(&mut b).unwrap();
        if n == 0 {
            return v;
        }
        v.extend_from_slice(&b[..n]);
    }
}

#[test]
fn our_client_connects_with_every_suite() {
    for suite in CipherSuite::ALL {
        let (scfg, mut ccfg, _) = pair(1);
        ccfg.suites = vec![suite];
        let mut c = Client::new(Arc::new(ccfg), HOST, NOW, &mut rng(2)).unwrap();
        let mut s = Server::new(scfg, &mut rng(3)).unwrap();
        pump(&mut c, &mut s).unwrap();
        assert!(!c.is_handshaking() && !s.is_handshaking(), "{suite:?}");
        assert_eq!((c.cipher_suite(), s.cipher_suite()), (Some(suite), Some(suite)));
        assert_eq!(s.server_name(), Some(HOST.as_bytes()));
        assert_eq!(c.server_key(), Some(("P-256", 256)));
        // Data both ways, larger than a record.
        let big: Vec<u8> = (0..70_000u32).map(|i| (i * 7) as u8).collect();
        let (mut at, mut got) = (0, Vec::new());
        while at < big.len() || got.len() < big.len() {
            at += c.write(&big[at..]).unwrap();
            pump(&mut c, &mut s).unwrap();
            got.extend(read_all_server(&mut s));
            pump(&mut c, &mut s).unwrap();
            got.extend(read_all_server(&mut s));
        }
        assert_eq!(got, big);
        assert_eq!(s.write(b"pong").unwrap(), 4);
        pump(&mut c, &mut s).unwrap();
        assert_eq!(read_all_client(&mut c), b"pong");
        // Closure.
        c.close();
        pump(&mut c, &mut s).unwrap();
        assert!(s.peer_closed());
        s.close();
        pump(&mut c, &mut s).unwrap();
        assert!(c.peer_closed());
    }
}

#[test]
fn hello_retry_request_path() {
    let (scfg, mut ccfg, _) = pair(4);
    ccfg.probe_hello_retry = true;
    let mut c = Client::new(Arc::new(ccfg), HOST, NOW, &mut rng(5)).unwrap();
    let mut s = Server::new(scfg, &mut rng(6)).unwrap();
    pump(&mut c, &mut s).unwrap();
    assert!(c.saw_hello_retry_request());
    assert!(!c.is_handshaking() && !s.is_handshaking());
    c.write(b"after a retry").unwrap();
    pump(&mut c, &mut s).unwrap();
    assert_eq!(read_all_server(&mut s), b"after a retry");
}

#[test]
fn key_updates_both_ways() {
    let (scfg, ccfg, _) = pair(7);
    let mut c = Client::new(Arc::new(ccfg), HOST, NOW, &mut rng(8)).unwrap();
    let mut s = Server::new(scfg, &mut rng(9)).unwrap();
    pump(&mut c, &mut s).unwrap();
    c.key_update(true).unwrap();
    c.write(b"one").unwrap();
    pump(&mut c, &mut s).unwrap();
    assert_eq!(read_all_server(&mut s), b"one");
    assert_eq!(s.key_updates_received, 1);
    // The server owes an update: it goes out before its next data.
    s.write(b"two").unwrap();
    pump(&mut c, &mut s).unwrap();
    assert_eq!(read_all_client(&mut c), b"two");
    assert_eq!((s.key_updates_sent, c.key_updates_received), (1, 1));
}

#[test]
fn a_client_that_does_not_pin_us_refuses() {
    let (scfg, _, _) = pair(10);
    let (_, other, _) = pair(11);
    let mut c = Client::new(Arc::new(other), HOST, NOW, &mut rng(12)).unwrap();
    let mut s = Server::new(scfg, &mut rng(13)).unwrap();
    assert!(pump(&mut c, &mut s).is_err());
    assert!(c.error().is_some());
}

#[test]
fn hellos_we_refuse() {
    let (scfg, _, _) = pair(14);
    // TLS 1.2 only: no supported_versions.
    let ch12 = {
        let mut b = vec![0x03, 0x03];
        b.extend_from_slice(&[0; 32]);
        b.push(0);
        b.extend_from_slice(&[0, 2, 0xc0, 0x2f, 1, 0, 0, 0]);
        let mut m = vec![1, 0, 0, b.len() as u8];
        m.extend(b);
        let mut r = vec![22, 3, 1, 0, m.len() as u8];
        r.extend(m);
        r
    };
    let mut s = Server::new(scfg.clone(), &mut rng(15)).unwrap();
    let sp = s.input_space();
    sp[..ch12.len()].copy_from_slice(&ch12);
    assert_eq!(s.input_filled(ch12.len()), Err(Error::ProtocolVersion));
    // An alert went out (protocol_version).
    assert_eq!(s.output()[..2], [21, 3]);
    // Not TLS at all (an RDP client that wanted no TLS, say).
    let mut s = Server::new(scfg, &mut rng(16)).unwrap();
    let sp = s.input_space();
    sp[..4].copy_from_slice(b"GET ");
    assert!(s.input_filled(4).is_err());
}

#[test]
fn garbage_hellos_fail_cleanly() {
    // Random bytes inside a plausible record and handshake header: errors, never a panic.
    let (scfg, _, _) = pair(17);
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..20_000 {
        let mut s = Server::new(scfg.clone(), &mut rng(18)).unwrap();
        let n = (x % 300) as usize;
        let mut b = Vec::with_capacity(n + 9);
        b.extend_from_slice(&[22, 3, 1, (n >> 8) as u8, n as u8]);
        b.extend_from_slice(&[1, 0, (n.saturating_sub(4) >> 8) as u8, n.saturating_sub(4) as u8]);
        for _ in 4..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            b.push(x as u8);
        }
        let take = b.len().min(s.input_space().len());
        s.input_space()[..take].copy_from_slice(&b[..take]);
        let _ = s.input_filled(take);
        x = x.wrapping_add(0x1234_5678);
    }
}

// ---- OpenSSL --------------------------------------------------------------------------------

#[test]
#[ignore]
fn openssl_s_client_connects() {
    // OpenSSL checks the validity against the real clock.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for seed in [20u8, 21] {
        openssl_against(seed, now);
    }
}

fn openssl_against(seed: u8, now: u64) {
    let (scfg, _, cert) = pair_at(seed, now);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = std::env::temp_dir().join(format!("vibe-tls-server-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pem = dir.join("server.pem");
    let b64 = base64(&cert);
    let mut text = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        text.push_str(std::str::from_utf8(line).unwrap());
        text.push('\n');
    }
    text.push_str("-----END CERTIFICATE-----\n");
    std::fs::write(&pem, text).unwrap();
    for suite in ["TLS_CHACHA20_POLY1305_SHA256", "TLS_AES_128_GCM_SHA256", "TLS_AES_256_GCM_SHA384"] {
        let mut child = std::process::Command::new("openssl")
            .args(["s_client", "-quiet", "-tls1_3", "-connect"])
            .arg(format!("127.0.0.1:{port}"))
            .args(["-servername", HOST, "-ciphersuites", suite, "-CAfile"])
            .arg(&pem)
            .args(["-verify_return_error", "-verify_hostname", HOST])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("openssl");
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        eprintln!("{suite}: connected");
        let mut s = Server::new(scfg.clone(), &mut rng(21)).unwrap();
        child.stdin.as_mut().unwrap().write_all(b"hello from openssl\n").unwrap();
        // Serve until the line arrives, answer, close.
        let mut got = Vec::new();
        let mut buf = vec![0u8; 20_000];
        while !got.ends_with(b"\n") {
            let out = s.output().to_vec();
            if !out.is_empty() {
                sock.write_all(&out).unwrap();
                s.consume_output(out.len());
            }
            let n = match sock.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    let _ = child.kill();
                    let out = child.wait_with_output().unwrap();
                    panic!(
                        "{suite}: read: {e} (handshaking {}, got {:?}); openssl: {} / {}",
                        s.is_handshaking(),
                        String::from_utf8_lossy(&got),
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            };
            eprintln!("{suite}: {n} bytes in");
            assert!(n > 0, "openssl hung up ({suite}): server error {:?}", s.error());
            let mut at = 0;
            while at < n {
                let sp = s.input_space();
                let k = sp.len().min(n - at);
                assert!(k > 0, "the server takes no more input: {:?}", s.error());
                sp[..k].copy_from_slice(&buf[at..at + k]);
                if let Err(e) = s.input_filled(k) {
                    let _ = sock.write_all(s.output());
                    drop(sock);
                    let out = child.wait_with_output().unwrap();
                    panic!("{suite}: {e:?}; openssl said: {}", String::from_utf8_lossy(&out.stderr));
                }
                at += k;
            }
            got.extend(read_all_server(&mut s));
        }
        assert_eq!(got, b"hello from openssl\n");
        assert_eq!(s.cipher_suite().map(|c| c.name()), Some(suite));
        s.write(b"hello from vibe\n").unwrap();
        s.close();
        sock.write_all(s.output()).unwrap();
        drop(sock);
        drop(child.stdin.take());
        eprintln!("{suite}: closed, waiting for openssl");
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello from vibe\n");
    }
}

fn base64(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}
