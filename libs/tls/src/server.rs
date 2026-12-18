//! The TLS 1.3 server state machine (RFC 8446): bytes and randomness in; bytes and
//! application data out, as [`Client`](crate::Client). For a device serving its own clients
//! (the RDP server): one certificate chain and its key ([`ServerConfig`]), x25519 only, no
//! PSKs, tickets or 0-RTT, no client certificates.
//!
//! ```text
//!   WaitClientHello ──(no x25519 share: HelloRetryRequest, once)──▶ WaitClientHello2
//!         │ ClientHello                                                   │ ClientHello
//!         ▼                                                               ▼
//!   ServerHello, [ChangeCipherSpec], EncryptedExtensions, Certificate, CertificateVerify,
//!   Finished ─▶ WaitFinished ─(the client's Finished verifies)─▶ Connected
//! ```
//!
//! Anything else at any point is fatal, as in the client. What a ClientHello must hold:
//! `supported_versions` with TLS 1.3, `supported_groups` with x25519, `signature_algorithms`
//! with our key's scheme, a cipher suite we have (our preference wins), the null compression
//! method only. Other extensions are ignored, `pre_shared_key` included (a full handshake
//! follows, as the RFC allows). Application data is accepted only after the client's
//! Finished; we send none before it either.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::ct;
use vibe_crypto::rand::CryptoRng;
use vibe_crypto::x25519::{PublicKey, SecretKey};
use vibe_crypto::zeroize::Zeroize;

use crate::cert::SigningKey;
use crate::client::{HRR_RANDOM, Limits};
use crate::codec::{Reader, begin, end, put_u16, put_u24};
use crate::error::{Error, Result, alert};
use crate::record::{
    ALERT, APPLICATION_DATA, CHANGE_CIPHER_SPEC, HANDSHAKE, MAX_PLAINTEXT, RecordIn, RecordOut,
};
use crate::suite::{
    CipherSuite, Opener, Sealer, Secret, Transcript, derive_secret, extract, finished_value,
    handshake_salt, master_secret, next_traffic_secret,
};

const CLIENT_HELLO: u8 = 1;
const SERVER_HELLO: u8 = 2;
const ENCRYPTED_EXTENSIONS: u8 = 8;
const CERTIFICATE: u8 = 11;
const CERTIFICATE_VERIFY: u8 = 15;
const FINISHED: u8 = 20;
const KEY_UPDATE: u8 = 24;

const EXT_SUPPORTED_GROUPS: u16 = 10;
const EXT_SIGNATURE_ALGORITHMS: u16 = 13;
const EXT_ALPN: u16 = 16;
const EXT_PRE_SHARED_KEY: u16 = 41;
const EXT_SUPPORTED_VERSIONS: u16 = 43;
const EXT_KEY_SHARE: u16 = 51;

const TLS13: u16 = 0x0304;
const X25519: u16 = 0x001d;

/// What a server is configured with (shared between connections).
pub struct ServerConfig {
    /// The certificate chain (DER), leaf first, and the leaf's key.
    pub chain: Vec<Vec<u8>>,
    pub key: SigningKey,
    /// ALPN protocols we speak, in preference order (empty: none negotiated).
    pub alpn: Vec<Vec<u8>>,
    /// Cipher suites, our preference first.
    pub suites: Vec<CipherSuite>,
    pub limits: Limits,
}

impl ServerConfig {
    pub fn new(chain: Vec<Vec<u8>>, key: SigningKey) -> ServerConfig {
        ServerConfig {
            chain,
            key,
            alpn: Vec::new(),
            suites: CipherSuite::ALL.to_vec(),
            limits: Limits::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    WaitClientHello,
    /// After a HelloRetryRequest: the second ClientHello.
    WaitClientHello2,
    WaitFinished,
    Connected,
}

struct Hs {
    key: SecretKey,
    transcript: Option<Transcript>,
    /// The suite chosen at the HelloRetryRequest (the second hello must allow it).
    hrr_suite: Option<CipherSuite>,
    c_hs: Option<Secret>,
}

/// A TLS 1.3 server connection.
pub struct Server {
    config: Arc<ServerConfig>,
    state: State,
    err: Option<Error>,
    hs: Option<Box<Hs>>,
    rx: RecordIn,
    tx: RecordOut,
    out_pos: usize,
    hs_buf: Vec<u8>,
    reading: Option<(usize, usize)>,
    suite: Option<CipherSuite>,
    c_ap: Option<Secret>,
    s_ap: Option<Secret>,
    alpn: Option<Vec<u8>>,
    sni: Option<Vec<u8>>,
    peer_closed: bool,
    write_closed: bool,
    update_owed: bool,
    random: [u8; 32],
    pub key_updates_received: u64,
    pub key_updates_sent: u64,
}

impl Server {
    /// A connection waiting for the client's hello. `rng` supplies our random and the x25519
    /// key (32 bytes each).
    pub fn new(config: Arc<ServerConfig>, rng: &mut dyn CryptoRng) -> Result<Server> {
        if config.suites.is_empty() || config.chain.is_empty() {
            return Err(Error::Internal("bad configuration (suites or chain)"));
        }
        let mut k = [0u8; 32];
        rng.fill_bytes(&mut k);
        let key = SecretKey::from_bytes(&k);
        k.zeroize();
        let mut random = [0u8; 32];
        rng.fill_bytes(&mut random);
        let mut tx = RecordOut::new();
        tx.plain_version = 0x0303;
        Ok(Server {
            config,
            state: State::WaitClientHello,
            err: None,
            hs: Some(Box::new(Hs {
                key,
                transcript: None,
                hrr_suite: None,
                c_hs: None,
            })),
            rx: RecordIn::new(),
            tx,
            out_pos: 0,
            hs_buf: Vec::new(),
            reading: None,
            suite: None,
            c_ap: None,
            s_ap: None,
            alpn: None,
            sni: None,
            peer_closed: false,
            write_closed: false,
            update_owed: false,
            random,
            key_updates_received: 0,
            key_updates_sent: 0,
        })
    }

    // ---- the glue's side (as Client's) ------------------------------------------------------

    pub fn output(&self) -> &[u8] {
        &self.tx.out[self.out_pos..]
    }

    pub fn consume_output(&mut self, n: usize) {
        self.out_pos = (self.out_pos + n).min(self.tx.out.len());
        if self.out_pos == self.tx.out.len() {
            self.tx.out.clear();
            self.out_pos = 0;
        } else if self.out_pos > 64 * 1024 {
            self.tx.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
    }

    pub fn input_space(&mut self) -> &mut [u8] {
        if self.err.is_some() || self.peer_closed {
            return &mut [];
        }
        self.rx.space()
    }

    pub fn input_filled(&mut self, n: usize) -> Result<()> {
        self.check()?;
        self.rx.filled(n);
        self.process()
    }

    pub fn input_eof(&mut self) -> Result<()> {
        self.check()?;
        if self.peer_closed {
            return Ok(());
        }
        let e = Error::Truncated {
            in_handshake: self.state != State::Connected,
        };
        self.err = Some(e);
        Err(e)
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        self.check()?;
        if self.reading.is_none() {
            self.process()?;
        }
        let Some((s, e)) = self.reading else {
            return Ok(0);
        };
        let n = out.len().min(e - s);
        out[..n].copy_from_slice(self.rx.buffer_range(s, s + n));
        if s + n == e {
            self.reading = None;
            self.rx.release_held();
            self.process()?;
        } else {
            self.reading = Some((s + n, e));
        }
        Ok(n)
    }

    pub fn readable(&self) -> usize {
        self.reading.map_or(0, |(s, e)| e - s)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.check()?;
        if self.write_closed {
            return Err(Error::Closed);
        }
        if self.state != State::Connected {
            return Ok(0);
        }
        let waiting = self.tx.out.len() - self.out_pos;
        let limit = self.config.limits.output_limit;
        if waiting >= limit || data.is_empty() {
            return Ok(0);
        }
        let n = data.len().min((limit - waiting).max(MAX_PLAINTEXT));
        let mut taken = 0;
        while taken < n {
            let k = (n - taken).min(MAX_PLAINTEXT);
            if self.update_owed || self.send_limit_reached() {
                self.guard(|s| s.send_key_update(false))?;
            }
            let r = self.tx.push(APPLICATION_DATA, &data[taken..taken + k]);
            self.guard(|_| r)?;
            taken += k;
        }
        Ok(taken)
    }

    pub fn close(&mut self) {
        if self.err.is_some() || self.write_closed {
            return;
        }
        self.write_closed = true;
        let _ = self.tx.push(ALERT, &[1, alert::CLOSE_NOTIFY]);
    }

    pub fn is_handshaking(&self) -> bool {
        self.state != State::Connected
    }

    pub fn peer_closed(&self) -> bool {
        self.peer_closed
    }

    pub fn error(&self) -> Option<Error> {
        self.err
    }

    pub fn cipher_suite(&self) -> Option<CipherSuite> {
        self.suite
    }

    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    /// The host name the client asked for (server_name), if any.
    pub fn server_name(&self) -> Option<&[u8]> {
        self.sni.as_deref()
    }

    // ---- internals ---------------------------------------------------------------------------

    fn check(&self) -> Result<()> {
        match self.err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn guard<T>(&mut self, f: impl FnOnce(&mut Server) -> Result<T>) -> Result<T> {
        match f(self) {
            Ok(v) => Ok(v),
            Err(e) => Err(self.fail(e)),
        }
    }

    fn fail(&mut self, e: Error) -> Error {
        if self.err.is_some() {
            return e;
        }
        self.err = Some(e);
        if let Some(a) = e.alert_to_send()
            && !self.write_closed
        {
            let _ = self.tx.push(ALERT, &[2, a]);
        }
        self.write_closed = true;
        self.reading = None;
        self.hs = None;
        e
    }

    fn limit(&self) -> u64 {
        match (self.config.limits.key_update_after, self.suite) {
            (Some(l), _) => l,
            (None, Some(s)) => s.record_limit(),
            (None, None) => u64::MAX,
        }
    }

    fn send_limit_reached(&self) -> bool {
        self.tx
            .key
            .as_ref()
            .is_some_and(|k| k.sequence() >= self.limit())
    }

    fn process(&mut self) -> Result<()> {
        self.check()?;
        while self.reading.is_none() && !self.peer_closed {
            let (rec, _) = match self.rx.next() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => return Err(self.fail(e)),
            };
            let r = self.handle_record(rec.typ, rec.start, rec.end, rec.protected);
            self.guard(|_| r)?;
        }
        Ok(())
    }

    fn handle_record(&mut self, typ: u8, start: usize, end: usize, protected: bool) -> Result<()> {
        // A client that gives up before its Finished (a certificate it refuses) sends its
        // alert unprotected: it has not switched keys yet.
        let early_alert = typ == ALERT && self.state == State::WaitFinished;
        if self.rx.key.is_some() && !protected && typ != CHANGE_CIPHER_SPEC && !early_alert {
            return Err(Error::unexpected(
                "unprotected record after the keys changed",
            ));
        }
        if typ != HANDSHAKE && !self.hs_buf.is_empty() {
            return Err(Error::unexpected(
                "record interleaved with a handshake message",
            ));
        }
        match typ {
            CHANGE_CIPHER_SPEC => {
                // Middlebox compatibility: one unprotected 0x01 before the client's Finished
                // (or before its second hello), dropped.
                let body = self.rx.buffer_range(start, end);
                if protected || body != [1] || self.state == State::Connected {
                    return Err(Error::unexpected("change_cipher_spec"));
                }
                Ok(())
            }
            ALERT => {
                let body = self.rx.buffer_range(start, end);
                if body.len() != 2 {
                    return Err(Error::decode("alert length"));
                }
                match body[1] {
                    alert::CLOSE_NOTIFY if self.state != State::Connected => {
                        Err(Error::Truncated { in_handshake: true })
                    }
                    alert::CLOSE_NOTIFY => {
                        self.peer_closed = true;
                        Ok(())
                    }
                    alert::USER_CANCELED => Ok(()),
                    d => Err(Error::AlertReceived(d)),
                }
            }
            HANDSHAKE => {
                if end == start {
                    return Err(Error::unexpected("empty handshake record"));
                }
                if self.hs_buf.len() + (end - start) > self.config.limits.max_handshake_message + 4
                {
                    return Err(Error::decode("handshake message too large"));
                }
                let mut buf = core::mem::take(&mut self.hs_buf);
                buf.extend_from_slice(self.rx.buffer_range(start, end));
                let r = self.handshake_messages(&mut buf);
                self.hs_buf = buf;
                r
            }
            APPLICATION_DATA => {
                if !protected || self.state != State::Connected {
                    return Err(Error::unexpected("application data before the handshake"));
                }
                if end > start {
                    self.rx.hold();
                    self.reading = Some((start, end));
                }
                Ok(())
            }
            _ => Err(Error::unexpected("record type")),
        }
    }

    fn handshake_messages(&mut self, buf: &mut Vec<u8>) -> Result<()> {
        let mut at = 0;
        let r = loop {
            let rest = &buf[at..];
            if rest.len() < 4 {
                break Ok(());
            }
            let len = (rest[1] as usize) << 16 | (rest[2] as usize) << 8 | rest[3] as usize;
            if len > self.config.limits.max_handshake_message {
                break Err(Error::decode("handshake message too large"));
            }
            if rest.len() < 4 + len {
                break Ok(());
            }
            let typ = rest[0];
            // The messages after which the client's key changes must end their record (5.1).
            if matches!(typ, CLIENT_HELLO | FINISHED | KEY_UPDATE) && rest.len() != 4 + len {
                break Err(Error::unexpected("handshake data spans a key change"));
            }
            let msg = &buf[at..at + 4 + len];
            at += 4 + len;
            if let Err(e) = self.handshake_message(typ, msg) {
                break Err(e);
            }
        };
        buf.drain(..at.min(buf.len()));
        r
    }

    fn handshake_message(&mut self, typ: u8, msg: &[u8]) -> Result<()> {
        let body = &msg[4..];
        match (self.state, typ) {
            (State::WaitClientHello | State::WaitClientHello2, CLIENT_HELLO) => {
                self.client_hello(body, msg)
            }
            (State::WaitFinished, FINISHED) => self.client_finished(body, msg),
            (State::Connected, KEY_UPDATE) => self.received_key_update(body),
            _ => Err(Error::unexpected("handshake message out of order")),
        }
    }

    fn hs(&mut self) -> Result<&mut Hs> {
        self.hs
            .as_deref_mut()
            .ok_or(Error::Internal("handshake state gone"))
    }

    fn client_hello(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let second = self.state == State::WaitClientHello2;
        let mut r = Reader::new(body);
        let legacy_version = r.u16()?;
        r.take(32)?; // random
        let sid = r.vec8()?;
        let suites = r.vec16()?;
        let compression = r.vec8()?;
        let exts = parse_extensions(r.vec16()?)?;
        r.finish()?;
        if legacy_version != 0x0303 && legacy_version != 0x0301 {
            return Err(Error::ProtocolVersion);
        }
        if sid.len() > 32 || suites.len() % 2 != 0 || suites.is_empty() {
            return Err(Error::decode("ClientHello fields"));
        }
        if compression != [0] {
            return Err(Error::illegal("compression methods"));
        }
        let versions = find(&exts, EXT_SUPPORTED_VERSIONS).ok_or(Error::ProtocolVersion)?;
        let mut vr = Reader::new(versions);
        let list = vr.vec8()?;
        vr.finish()?;
        if !u16s(list).any(|v| v == TLS13) {
            return Err(Error::ProtocolVersion);
        }
        // Our preference among theirs.
        let offered: Vec<u16> = u16s(suites).collect();
        let suite = self
            .config
            .suites
            .iter()
            .copied()
            .find(|s| offered.contains(&s.code()))
            .ok_or(Error::proto(alert::HANDSHAKE_FAILURE, "no common cipher suite"))?;
        if let Some(h) = self.hs()?.hrr_suite
            && h != suite
        {
            return Err(Error::illegal("second ClientHello changed the suite"));
        }
        let groups = find(&exts, EXT_SUPPORTED_GROUPS)
            .ok_or(Error::proto(alert::MISSING_EXTENSION, "no supported_groups"))?;
        let mut gr = Reader::new(groups);
        let glist = gr.vec16()?;
        gr.finish()?;
        if !u16s(glist).any(|g| g == X25519) {
            return Err(Error::proto(alert::HANDSHAKE_FAILURE, "no x25519"));
        }
        let sigs = find(&exts, EXT_SIGNATURE_ALGORITHMS)
            .ok_or(Error::proto(alert::MISSING_EXTENSION, "no signature_algorithms"))?;
        let mut sr = Reader::new(sigs);
        let slist = sr.vec16()?;
        sr.finish()?;
        let want = self.config.key.scheme();
        if !u16s(slist).any(|s| s == want) {
            return Err(Error::proto(
                alert::HANDSHAKE_FAILURE,
                "the client does not take our key's signature scheme",
            ));
        }
        // pre_shared_key, when present, must be the last extension (4.2.11); we ignore it.
        if let Some(i) = exts.iter().position(|(t, _)| *t == EXT_PRE_SHARED_KEY)
            && i + 1 != exts.len()
        {
            return Err(Error::illegal("pre_shared_key is not the last extension"));
        }
        let share = match find(&exts, EXT_KEY_SHARE) {
            Some(ks) => {
                let mut kr = Reader::new(ks);
                let mut shares = Reader::new(kr.vec16()?);
                kr.finish()?;
                let mut found = None;
                while !shares.is_empty() {
                    let g = shares.u16()?;
                    let k = shares.vec16()?;
                    if g == X25519 && found.is_none() {
                        found = Some(k);
                    }
                }
                found
            }
            None => return Err(Error::proto(alert::MISSING_EXTENSION, "no key_share")),
        };
        if let Some(name) = find(&exts, 0) {
            // server_name: the first host_name entry, kept for the caller.
            let mut nr = Reader::new(name);
            if let Ok(l) = nr.vec16() {
                let mut lr = Reader::new(l);
                if lr.u8().ok() == Some(0)
                    && let Ok(h) = lr.vec16()
                {
                    self.sni = Some(h.to_vec());
                }
            }
        }
        let alg = suite.hash();
        let Some(share) = share else {
            if second {
                return Err(Error::illegal("second ClientHello without an x25519 share"));
            }
            // One HelloRetryRequest asking for x25519.
            let mut t = Transcript::restart_with_message_hash(alg, msg);
            let hrr = self.server_hello_msg(&HRR_RANDOM, sid, suite, None);
            t.update(&hrr);
            let hs = self.hs()?;
            hs.transcript = Some(t);
            hs.hrr_suite = Some(suite);
            self.tx.push(HANDSHAKE, &hrr)?;
            if !sid.is_empty() {
                self.tx.push(CHANGE_CIPHER_SPEC, &[1])?;
            }
            self.state = State::WaitClientHello2;
            return Ok(());
        };
        let peer: [u8; 32] = share
            .try_into()
            .map_err(|_| Error::illegal("x25519 key share length"))?;
        if let Some(a) = find(&exts, EXT_ALPN) {
            let mut ar = Reader::new(a);
            let mut list = Reader::new(ar.vec16()?);
            ar.finish()?;
            let mut theirs = Vec::new();
            while !list.is_empty() {
                theirs.push(list.vec8()?);
            }
            self.alpn = self
                .config
                .alpn
                .iter()
                .find(|p| theirs.contains(&p.as_slice()))
                .cloned();
            if self.alpn.is_none() && !self.config.alpn.is_empty() {
                return Err(Error::proto(alert::NO_APPLICATION_PROTOCOL, "no common ALPN protocol"));
            }
        }
        // The key schedule (7.1): handshake secrets over ClientHello..ServerHello.
        let mut transcript = match self.hs()?.transcript.take() {
            Some(t) => t,
            None => Transcript::new(alg),
        };
        transcript.update(msg);
        let our_share = *self.hs()?.key.public_key().as_bytes();
        let sh = self.server_hello_msg(&self.random.clone(), sid, suite, Some(&our_share));
        transcript.update(&sh);
        let salt = handshake_salt(alg);
        let hs_secret = self
            .hs()?
            .key
            .agree(&PublicKey(peer), |shared| extract(alg, salt.as_bytes(), shared))
            .map_err(|_| Error::illegal("x25519 shared secret is zero"))?;
        let th = transcript.current();
        let c_hs = derive_secret(alg, &hs_secret, b"c hs traffic", th.as_bytes());
        let s_hs = derive_secret(alg, &hs_secret, b"s hs traffic", th.as_bytes());
        self.tx.push(HANDSHAKE, &sh)?;
        if !sid.is_empty() && !second {
            self.tx.push(CHANGE_CIPHER_SPEC, &[1])?;
        }
        self.tx.key = Some(Sealer::new(suite, &s_hs));
        self.rx.key = Some(Opener::new(suite, &c_hs));
        self.suite = Some(suite);

        // EncryptedExtensions, Certificate, CertificateVerify, Finished.
        let mut ee = vec![ENCRYPTED_EXTENSIONS];
        let b = begin(&mut ee, 3);
        let e = begin(&mut ee, 2);
        if let Some(p) = &self.alpn {
            put_u16(&mut ee, EXT_ALPN);
            let x = begin(&mut ee, 2);
            let l = begin(&mut ee, 2);
            ee.push(p.len() as u8);
            ee.extend_from_slice(p);
            end(&mut ee, l, 2);
            end(&mut ee, x, 2);
        }
        end(&mut ee, e, 2);
        end(&mut ee, b, 3);
        transcript.update(&ee);
        self.tx.push(HANDSHAKE, &ee)?;

        let mut cert = vec![CERTIFICATE];
        let b = begin(&mut cert, 3);
        cert.push(0); // empty context
        let l = begin(&mut cert, 3);
        for c in &self.config.chain {
            put_u24(&mut cert, c.len());
            cert.extend_from_slice(c);
            put_u16(&mut cert, 0);
        }
        end(&mut cert, l, 3);
        end(&mut cert, b, 3);
        transcript.update(&cert);
        self.tx.push(HANDSHAKE, &cert)?;

        let th = transcript.current();
        let mut content = Vec::with_capacity(64 + 34 + 48);
        content.extend_from_slice(&[0x20; 64]);
        content.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        content.extend_from_slice(th.as_bytes());
        let sig = self.config.key.sign(&content);
        let mut cv = vec![CERTIFICATE_VERIFY];
        let b = begin(&mut cv, 3);
        put_u16(&mut cv, self.config.key.scheme());
        put_u16(&mut cv, sig.len() as u16);
        cv.extend_from_slice(&sig);
        end(&mut cv, b, 3);
        transcript.update(&cv);
        self.tx.push(HANDSHAKE, &cv)?;

        let th = transcript.current();
        let fin = finished_value(alg, &s_hs, th.as_bytes());
        let mut f = vec![FINISHED];
        put_u24(&mut f, alg.output_len());
        f.extend_from_slice(fin.as_bytes());
        transcript.update(&f);
        self.tx.push(HANDSHAKE, &f)?;

        // Application secrets over the transcript through our Finished; our sending key
        // changes now, the client's after its Finished.
        let th = transcript.current();
        let master = master_secret(alg, &hs_secret);
        let c_ap = derive_secret(alg, &master, b"c ap traffic", th.as_bytes());
        let s_ap = derive_secret(alg, &master, b"s ap traffic", th.as_bytes());
        self.tx.key = Some(Sealer::new(suite, &s_ap));
        self.c_ap = Some(c_ap);
        self.s_ap = Some(s_ap);
        let hs = self.hs()?;
        hs.transcript = Some(transcript);
        hs.c_hs = Some(c_hs);
        self.state = State::WaitFinished;
        Ok(())
    }

    /// A ServerHello (or, with [`HRR_RANDOM`], a HelloRetryRequest asking for x25519).
    fn server_hello_msg(
        &self,
        random: &[u8; 32],
        sid: &[u8],
        suite: CipherSuite,
        share: Option<&[u8; 32]>,
    ) -> Vec<u8> {
        let mut m = vec![SERVER_HELLO];
        let b = begin(&mut m, 3);
        put_u16(&mut m, 0x0303);
        m.extend_from_slice(random);
        m.push(sid.len() as u8);
        m.extend_from_slice(sid);
        put_u16(&mut m, suite.code());
        m.push(0);
        let e = begin(&mut m, 2);
        put_u16(&mut m, EXT_SUPPORTED_VERSIONS);
        m.extend_from_slice(&[0, 2, 0x03, 0x04]);
        put_u16(&mut m, EXT_KEY_SHARE);
        match share {
            Some(k) => {
                m.extend_from_slice(&[0, 36, 0x00, 0x1d, 0, 32]);
                m.extend_from_slice(k);
            }
            // HelloRetryRequest: the selected group only.
            None => m.extend_from_slice(&[0, 2, 0x00, 0x1d]),
        }
        end(&mut m, e, 2);
        end(&mut m, b, 3);
        m
    }

    fn client_finished(&mut self, body: &[u8], msg: &[u8]) -> Result<()> {
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        let alg = suite.hash();
        let hs = self.hs()?;
        let t = hs.transcript.as_ref().ok_or(Error::Internal("no transcript"))?;
        let th = t.current();
        let c_hs = hs.c_hs.as_ref().ok_or(Error::Internal("no secret"))?;
        let expected = finished_value(alg, c_hs, th.as_bytes());
        if !ct::eq_bytes(expected.as_bytes(), body).into_bool() {
            return Err(Error::proto(
                alert::DECRYPT_ERROR,
                "client Finished does not verify",
            ));
        }
        let _ = msg;
        let c_ap = self.c_ap.as_ref().ok_or(Error::Internal("no secret"))?;
        self.rx.key = Some(Opener::new(suite, c_ap));
        self.hs = None;
        self.state = State::Connected;
        Ok(())
    }

    fn received_key_update(&mut self, body: &[u8]) -> Result<()> {
        let request = match body {
            [0] => false,
            [1] => true,
            [_] => return Err(Error::illegal("KeyUpdate request_update")),
            _ => return Err(Error::decode("KeyUpdate length")),
        };
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        let c = self.c_ap.as_ref().ok_or(Error::Internal("no secret"))?;
        let next = next_traffic_secret(suite.hash(), c);
        self.rx.key = Some(Opener::new(suite, &next));
        self.c_ap = Some(next);
        self.key_updates_received += 1;
        if request && !self.write_closed {
            self.update_owed = true;
        }
        Ok(())
    }

    fn send_key_update(&mut self, request_peer: bool) -> Result<()> {
        let suite = self.suite.ok_or(Error::Internal("no suite"))?;
        self.tx
            .push(HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, request_peer as u8])?;
        let s = self.s_ap.as_ref().ok_or(Error::Internal("no secret"))?;
        let next = next_traffic_secret(suite.hash(), s);
        self.tx.key = Some(Sealer::new(suite, &next));
        self.s_ap = Some(next);
        self.key_updates_sent += 1;
        self.update_owed = false;
        Ok(())
    }
}

/// An extension block: (type, body) pairs, no type twice (4.2).
fn parse_extensions(b: &[u8]) -> Result<Vec<(u16, &[u8])>> {
    let mut r = Reader::new(b);
    let mut v: Vec<(u16, &[u8])> = Vec::new();
    while !r.is_empty() {
        let t = r.u16()?;
        let body = r.vec16()?;
        if v.iter().any(|(x, _)| *x == t) {
            return Err(Error::illegal("extension sent twice"));
        }
        if v.len() >= 64 {
            return Err(Error::decode("too many extensions"));
        }
        v.push((t, body));
    }
    Ok(v)
}

/// A list of big-endian 16-bit values (an odd trailing byte is ignored).
fn u16s(b: &[u8]) -> impl Iterator<Item = u16> + '_ {
    b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c))
}

fn find<'a>(exts: &[(u16, &'a [u8])], t: u16) -> Option<&'a [u8]> {
    exts.iter().find(|(x, _)| *x == t).map(|(_, b)| *b)
}

impl core::fmt::Debug for Server {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Server")
            .field("state", &self.state)
            .field("suite", &self.suite)
            .finish_non_exhaustive()
    }
}
