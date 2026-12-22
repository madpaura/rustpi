//! The hands-free profile's audio gateway side (HFP 1.7): the AT commands a headset sends over
//! its serial channel ([`crate::rfcomm`]) and our answers, codec choice, and the voice stream's
//! framing. We are the "phone": one with no calls, which opens the voice link to use the
//! headset's microphone, as phones do for their voice assistant.
//!
//! [`Ag`] is fed the bytes received and gives bytes to send and [`Ev`]ents.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// What we do (`+BRSF`): voice recognition, enhanced call status, codec negotiation.
const FEATURES: u32 = 1 << 2 | 1 << 6 | 1 << 9;
/// The same for our service record: voice recognition, wideband speech.
pub const SDP_FEATURES: u16 = 1 << 2 | 1 << 5;
// The headset's features.
const HF_VOICE_RECOGNITION: u32 = 1 << 3;
const HF_CODECS: u32 = 1 << 7;
/// The longest command line taken.
const MAX_LINE: usize = 512;

/// How speech travels on the voice link (the numbers of `+BCS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// 8 kHz, coded by the controller: 16-bit samples cross HCI.
    Cvsd = 1,
    /// 16 kHz, coded by the host: [`MsbcSilence`]'s framing crosses HCI.
    Msbc = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    /// The service level connection is up: voice links may be opened.
    Ready,
    /// Open the voice link with this codec now.
    Open(Codec),
    /// The headset wants a voice link (its own request; [`Ag::open`] if we agree).
    AudioWanted,
    /// Its voice-assistant button: pressed to talk (true), or done.
    Assistant(bool),
    /// Its microphone's gain, 0..=15.
    MicGain(u8),
}

#[derive(Default)]
pub struct Ag {
    line: Vec<u8>,
    /// The headset's features and codecs.
    features: u32,
    msbc: bool,
    ready: bool,
    /// The codec offered with `+BCS`, not confirmed yet.
    offered: Option<Codec>,
    /// Voice recognition announced.
    assistant: bool,
}

impl Ag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The best codec both sides have.
    pub fn best(&self) -> Codec {
        if self.msbc && self.features & HF_CODECS != 0 {
            Codec::Msbc
        } else {
            Codec::Cvsd
        }
    }

    /// Asks for a voice link with `codec`: [`Ev::Open`] says when to open it (at once for a
    /// headset that does not choose codecs).
    pub fn open(&mut self, codec: Codec, out: &mut Vec<u8>, ev: &mut Vec<Ev>) {
        if !self.ready {
            return;
        }
        if self.features & HF_VOICE_RECOGNITION != 0 && !self.assistant {
            self.assistant = true;
            say(out, "+BVRA: 1");
        }
        if self.features & HF_CODECS != 0 {
            self.offered = Some(codec);
            let mut s = String::new();
            let _ = write!(s, "+BCS: {}", codec as u8);
            say(out, &s);
        } else {
            ev.push(Ev::Open(Codec::Cvsd));
        }
    }

    /// The voice link is no longer wanted.
    pub fn close(&mut self, out: &mut Vec<u8>) {
        self.offered = None;
        if self.assistant {
            self.assistant = false;
            say(out, "+BVRA: 0");
        }
    }

    /// Bytes from the headset.
    pub fn handle(&mut self, data: &[u8], out: &mut Vec<u8>, ev: &mut Vec<Ev>) {
        for &b in data {
            match b {
                b'\r' => {
                    let line = core::mem::take(&mut self.line);
                    if let Ok(l) = core::str::from_utf8(&line)
                        && !l.trim().is_empty()
                    {
                        self.command(l.trim(), out, ev);
                    }
                }
                b'\n' => {}
                _ if self.line.len() < MAX_LINE => self.line.push(b),
                _ => {}
            }
        }
    }

    fn command(&mut self, l: &str, out: &mut Vec<u8>, ev: &mut Vec<Ev>) {
        let Some(c) = l
            .get(..2)
            .filter(|p| p.eq_ignore_ascii_case("AT"))
            .map(|_| &l[2..])
        else {
            say(out, "ERROR");
            return;
        };
        let (name, arg) = match c.split_once('=') {
            Some((n, a)) => (n, Some(a.trim())),
            None => (c, None),
        };
        let number = arg.and_then(|a| a.parse::<u32>().ok());
        let mut after = None;
        let ok = match (name, arg) {
            ("+BRSF", Some(_)) => {
                self.features = number.unwrap_or(0);
                let mut s = String::new();
                let _ = write!(s, "+BRSF: {FEATURES}");
                say(out, &s);
                true
            }
            ("+BAC", Some(a)) => {
                self.msbc = a.split(',').any(|c| c.trim() == "2");
                // Sent instead of a confirmation: the offer was not to its liking.
                if self.offered.is_some() {
                    after = Some(self.best());
                }
                true
            }
            ("+CIND", Some("?")) => {
                say(
                    out,
                    "+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),\
                     (\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),\
                     (\"battchg\",(0-5))",
                );
                true
            }
            ("+CIND?", None) => {
                say(out, "+CIND: 1,0,0,0,5,0,5");
                true
            }
            ("+CMER", Some(_)) => {
                if !self.ready {
                    self.ready = true;
                    ev.push(Ev::Ready);
                }
                true
            }
            ("+CHLD", Some("?")) => {
                say(out, "+CHLD: (0,1,2,3)");
                true
            }
            ("+BCS", Some(_)) => {
                let c = self.offered.take();
                match c {
                    Some(c) if number == Some(c as u32) => {
                        ev.push(Ev::Open(c));
                        true
                    }
                    _ => false,
                }
            }
            ("+BCC", None) => {
                ev.push(Ev::AudioWanted);
                true
            }
            ("+BVRA", Some(_)) => {
                self.assistant = number == Some(1);
                ev.push(Ev::Assistant(self.assistant));
                true
            }
            ("+VGM", Some(_)) => {
                ev.push(Ev::MicGain(number.unwrap_or(0).min(15) as u8));
                true
            }
            ("+COPS?", None) => {
                say(out, "+COPS: 0,0,\"RustPi\"");
                true
            }
            // Settings with nothing behind them here, and questions whose answer is "none".
            (
                "+VGS" | "+CMEE" | "+CLIP" | "+CCWA" | "+BIA" | "+COPS" | "+NREC" | "+BIEV"
                | "+CSCS" | "+CGMI" | "+CGMM",
                Some(_),
            )
            | ("+CLCC" | "+CNUM" | "+CHUP" | "", None) => true,
            // Calls, the phone book, makers' own commands: not here.
            _ => false,
        };
        say(out, if ok { "OK" } else { "ERROR" });
        if let Some(c) = after {
            self.open(c, out, ev);
        }
    }
}

/// A result code line.
fn say(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(s.as_bytes());
    out.extend_from_slice(b"\r\n");
}

/// The mSBC frame of silence (what `vibe-sbc` makes of zeros; the kernel has no encoder).
pub const MSBC_SILENCE: [u8; 57] = [
    0xad, 0x00, 0x00, 0xc5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76,
    0xdb, 0x6d, 0xdd, 0xb6, 0xdb, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6d, 0xdd,
    0xb6, 0xdb, 0x77, 0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6d, 0xdd, 0xb6, 0xdb, 0x77,
    0x6d, 0xb6, 0xdd, 0xdb, 0x6d, 0xb7, 0x76, 0xdb, 0x6c,
];

/// An endless silent wideband stream: each frame in 60 bytes, a synchronization header (0x01
/// and one of four sequence bytes), the frame, a zero.
#[derive(Default)]
pub struct MsbcSilence {
    at: usize,
    seq: usize,
}

impl MsbcSilence {
    pub fn fill(&mut self, out: &mut [u8]) {
        for o in out {
            *o = match self.at {
                0 => 0x01,
                1 => [0x08, 0x38, 0xc8, 0xf8][self.seq],
                59 => 0,
                n => MSBC_SILENCE[n - 2],
            };
            self.at += 1;
            if self.at == 60 {
                self.at = 0;
                self.seq = (self.seq + 1) % 4;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tell(ag: &mut Ag, s: &str) -> (String, Vec<Ev>) {
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        ag.handle(s.as_bytes(), &mut out, &mut ev);
        let text = String::from_utf8(out).unwrap();
        (text.replace("\r\n\r\n", "|").replace("\r\n", ""), ev)
    }

    fn connected(features: u32) -> Ag {
        let mut ag = Ag::new();
        let mut s = String::new();
        let _ = write!(s, "AT+BRSF={features}\r");
        assert_eq!(tell(&mut ag, &s).0, "+BRSF: 580|OK");
        if features & HF_CODECS != 0 {
            assert_eq!(tell(&mut ag, "AT+BAC=1,2\r").0, "OK");
        }
        assert!(tell(&mut ag, "AT+CIND=?\r").0.ends_with("|OK"));
        assert_eq!(tell(&mut ag, "AT+CIND?\r").0, "+CIND: 1,0,0,0,5,0,5|OK");
        assert!(!ag.is_ready());
        // In pieces, as serial data comes.
        assert_eq!(tell(&mut ag, "AT+CMER=3,").0, "");
        let r = tell(&mut ag, "0,0,1\r");
        assert_eq!((r.0.as_str(), &r.1[..]), ("OK", &[Ev::Ready][..]));
        ag
    }

    #[test]
    fn a_wideband_headset() {
        let mut ag = connected(HF_CODECS | HF_VOICE_RECOGNITION);
        assert_eq!(ag.best(), Codec::Msbc);
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        ag.open(ag.best(), &mut out, &mut ev);
        assert_eq!(out, b"\r\n+BVRA: 1\r\n\r\n+BCS: 2\r\n");
        assert!(ev.is_empty());
        let r = tell(&mut ag, "AT+BCS=2\r");
        assert_eq!(
            (r.0.as_str(), &r.1[..]),
            ("OK", &[Ev::Open(Codec::Msbc)][..])
        );
        // Not offered any more.
        assert_eq!(tell(&mut ag, "AT+BCS=2\r").0, "ERROR");
        out.clear();
        ag.close(&mut out);
        assert_eq!(out, b"\r\n+BVRA: 0\r\n");
    }

    #[test]
    fn a_headset_that_changes_its_mind() {
        let mut ag = connected(HF_CODECS);
        ag.open(Codec::Msbc, &mut Vec::new(), &mut Vec::new());
        assert_eq!(tell(&mut ag, "AT+BAC=1\r").0, "OK|+BCS: 1");
        assert_eq!(tell(&mut ag, "AT+BCS=1\r").1, [Ev::Open(Codec::Cvsd)]);
    }

    #[test]
    fn an_old_headset_opens_at_once() {
        let mut ag = connected(0);
        let mut ev = Vec::new();
        ag.open(ag.best(), &mut Vec::new(), &mut ev);
        assert_eq!(ev, [Ev::Open(Codec::Cvsd)]);
    }

    #[test]
    fn odd_input() {
        let mut ag = connected(0);
        assert_eq!(tell(&mut ag, "hello\r").0, "ERROR");
        assert_eq!(tell(&mut ag, "AT+XAPL=1,2\r").0, "ERROR");
        assert_eq!(tell(&mut ag, "ATD5551234;\r").0, "ERROR");
        assert_eq!(tell(&mut ag, "\r\r\n").0, "");
        assert_eq!(tell(&mut ag, "AT+BVRA=1\r").1, [Ev::Assistant(true)]);
        assert_eq!(tell(&mut ag, "\u{e9}\u{e9}\r").0, "ERROR");
        let long: String = core::iter::repeat_n('x', 100_000).collect();
        tell(&mut ag, &long);
        assert!(ag.line.len() <= MAX_LINE);
    }

    #[test]
    fn silence_is_what_the_encoder_makes() {
        let mut e = vibe_sbc::Encoder::new(vibe_sbc::Config::MSBC).unwrap();
        let mut f = [0u8; vibe_sbc::MAX_FRAME];
        let n = e.encode(&[0; 120], &mut f);
        assert_eq!(f[..n], MSBC_SILENCE);
        let (mut a, mut b) = ([0u8; 240], [0u8; 240]);
        MsbcSilence::default().fill(&mut a);
        let mut s = MsbcSilence::default();
        b.chunks_mut(7).for_each(|c| s.fill(c));
        assert_eq!(a, b);
        assert_eq!([a[1], a[61], a[121], a[181]], [0x08, 0x38, 0xc8, 0xf8]);
    }
}
