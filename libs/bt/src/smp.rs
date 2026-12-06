//! SMP, the LE security manager (Core Vol 3 Part H): legacy pairing as the initiator (Just
//! Works, or passkey entry with the passkey shown here and typed on the device), the keys the
//! device distributes, and resolving its private addresses.
//!
//! Values are little-endian byte arrays as on the air; the spec's security function `e` is
//! AES-128 on big-endian values, so [`e`] reverses around the cipher. The AES block function
//! comes from the caller (`vibe-crypto` in the kernel): `aes(key, block)` encrypts in place.

/// AES-128 block encryption supplied by the caller: (key, block in place), standard byte order.
pub type Aes = dyn Fn(&[u8; 16], &mut [u8; 16]);

pub const PAIRING_REQUEST: u8 = 0x01;
pub const PAIRING_RESPONSE: u8 = 0x02;
pub const PAIRING_CONFIRM: u8 = 0x03;
pub const PAIRING_RANDOM: u8 = 0x04;
pub const PAIRING_FAILED: u8 = 0x05;
pub const ENCRYPTION_INFORMATION: u8 = 0x06;
pub const MASTER_IDENTIFICATION: u8 = 0x07;
pub const IDENTITY_INFORMATION: u8 = 0x08;
pub const IDENTITY_ADDRESS_INFORMATION: u8 = 0x09;
pub const SIGNING_INFORMATION: u8 = 0x0a;
pub const SECURITY_REQUEST: u8 = 0x0b;

// IO capabilities.
pub const IO_DISPLAY_ONLY: u8 = 0x00;
pub const IO_DISPLAY_YES_NO: u8 = 0x01;
pub const IO_KEYBOARD_ONLY: u8 = 0x02;
pub const IO_NO_INPUT_NO_OUTPUT: u8 = 0x03;
pub const IO_KEYBOARD_DISPLAY: u8 = 0x04;

// AuthReq bits.
pub const AUTH_BONDING: u8 = 0x01;
pub const AUTH_MITM: u8 = 0x04;
pub const AUTH_SC: u8 = 0x08;

// Key distribution bits.
pub const KEY_ENC: u8 = 0x01;
pub const KEY_ID: u8 = 0x02;

// Pairing Failed reasons.
pub const FAIL_PASSKEY_ENTRY: u8 = 0x01;
pub const FAIL_CONFIRM_VALUE: u8 = 0x04;
pub const FAIL_PAIRING_NOT_SUPPORTED: u8 = 0x05;
pub const FAIL_ENCRYPTION_KEY_SIZE: u8 = 0x06;
pub const FAIL_UNSPECIFIED: u8 = 0x08;
pub const FAIL_AUTH_REQUIREMENTS: u8 = 0x03;

pub fn fail_reason(r: u8) -> &'static str {
    match r {
        0x01 => "passkey entry failed",
        0x02 => "OOB not available",
        0x03 => "authentication requirements",
        0x04 => "confirm value failed (wrong passkey?)",
        0x05 => "pairing not supported",
        0x06 => "encryption key size",
        0x07 => "command not supported",
        0x08 => "unspecified reason",
        0x09 => "repeated attempts",
        0x0b => "DHKey check failed",
        _ => "error",
    }
}

/// The 7-byte Pairing Request this host sends: IO capability `io`, bonding (+ MITM when
/// `mitm`), legacy pairing only (no Secure Connections: this host has no constant-time
/// P-256), 16-byte keys, nothing distributed by us, the device's LTK and identity asked for.
pub fn pairing_request(io: u8, mitm: bool) -> [u8; 7] {
    [
        PAIRING_REQUEST,
        io,
        0,
        AUTH_BONDING | if mitm { AUTH_MITM } else { 0 },
        16,
        0,
        KEY_ENC | KEY_ID,
    ]
}

/// How the pairing is authenticated, from both sides' IO capabilities (Core Vol 3 Part H,
/// table 2.8, legacy pairing), this host being the initiator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    JustWorks,
    /// This host shows a passkey, the device's user types it.
    PasskeyShown,
    /// The device shows a passkey, this host's user types it (not offered: this host
    /// declares a display only).
    PasskeyTyped,
}

pub fn method(initiator_io: u8, responder_io: u8, mitm: bool) -> Method {
    if !mitm {
        return Method::JustWorks;
    }
    use Method::*;
    match (initiator_io, responder_io) {
        (_, IO_NO_INPUT_NO_OUTPUT) | (IO_NO_INPUT_NO_OUTPUT, _) => JustWorks,
        (IO_DISPLAY_ONLY | IO_DISPLAY_YES_NO, IO_KEYBOARD_ONLY | IO_KEYBOARD_DISPLAY) => {
            PasskeyShown
        }
        (IO_KEYBOARD_ONLY, IO_DISPLAY_ONLY | IO_DISPLAY_YES_NO | IO_KEYBOARD_DISPLAY) => {
            PasskeyTyped
        }
        (IO_KEYBOARD_DISPLAY, IO_DISPLAY_ONLY | IO_DISPLAY_YES_NO) => PasskeyTyped,
        (IO_KEYBOARD_ONLY, IO_KEYBOARD_ONLY) => PasskeyTyped,
        (IO_KEYBOARD_DISPLAY, IO_KEYBOARD_DISPLAY) => PasskeyShown,
        _ => JustWorks,
    }
}

/// The temporary key: 0 for Just Works, the passkey (0..=999999) for passkey entry.
pub fn tk(passkey: Option<u32>) -> [u8; 16] {
    let mut k = [0u8; 16];
    if let Some(p) = passkey {
        k[..4].copy_from_slice(&p.to_le_bytes());
    }
    k
}

fn rev(x: &[u8; 16]) -> [u8; 16] {
    let mut r = *x;
    r.reverse();
    r
}

/// The security function `e` on little-endian values.
pub fn e(aes: &Aes, key: &[u8; 16], plain: &[u8; 16]) -> [u8; 16] {
    let mut b = rev(plain);
    aes(&rev(key), &mut b);
    rev(&b)
}

fn xor(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    core::array::from_fn(|i| a[i] ^ b[i])
}

/// A device address with its type, as SMP mixes it in: (type: 0 public / 1 random, address).
pub type Addr = (u8, [u8; 6]);

/// `c1`: the confirm value of random `r`, from the temporary key, both pairing PDUs (7 bytes
/// each, opcode first) and the initiator's and responder's addresses.
pub fn c1(
    aes: &Aes,
    k: &[u8; 16],
    r: &[u8; 16],
    preq: &[u8; 7],
    pres: &[u8; 7],
    initiator: Addr,
    responder: Addr,
) -> [u8; 16] {
    // p1 = pres || preq || rat' || iat' (iat' in the least significant octet).
    let mut p1 = [0u8; 16];
    p1[0] = initiator.0;
    p1[1] = responder.0;
    p1[2..9].copy_from_slice(preq);
    p1[9..16].copy_from_slice(pres);
    // p2 = padding || ia || ra (ra least significant).
    let mut p2 = [0u8; 16];
    p2[..6].copy_from_slice(&responder.1);
    p2[6..12].copy_from_slice(&initiator.1);
    let t = e(aes, k, &xor(r, &p1));
    e(aes, k, &xor(&t, &p2))
}

/// `s1`: the short-term key from the temporary key and both randoms (`r1` the responder's,
/// `r2` the initiator's).
pub fn s1(aes: &Aes, k: &[u8; 16], r1: &[u8; 16], r2: &[u8; 16]) -> [u8; 16] {
    let mut r = [0u8; 16];
    r[..8].copy_from_slice(&r2[..8]);
    r[8..].copy_from_slice(&r1[..8]);
    e(aes, k, &r)
}

/// `ah`: the 24-bit hash of a resolvable private address's random part `prand` under `irk`.
pub fn ah(aes: &Aes, irk: &[u8; 16], prand: [u8; 3]) -> [u8; 3] {
    let mut r = [0u8; 16];
    r[..3].copy_from_slice(&prand);
    let h = e(aes, irk, &r);
    [h[0], h[1], h[2]]
}

/// Whether random address `addr` (wire order) is a resolvable private address made from `irk`.
pub fn resolves(aes: &Aes, irk: &[u8; 16], addr: &[u8; 6]) -> bool {
    // Resolvable: the two most significant bits are 0b01.
    addr[5] >> 6 == 0b01 && ah(aes, irk, [addr[3], addr[4], addr[5]]) == [addr[0], addr[1], addr[2]]
}

/// What a bonded device gave us: its long-term key for re-encryption and its identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    pub ltk: Option<[u8; 16]>,
    pub ediv: u16,
    pub rand: [u8; 8],
    pub irk: Option<[u8; 16]>,
    /// Identity address (type, address) if distributed.
    pub identity: Option<Addr>,
    /// The LTK's identifier (EDIV, Rand) arrived.
    pub master: bool,
}

impl Keys {
    /// Takes in one key distribution PDU; whether it was one.
    pub fn take(&mut self, p: &[u8]) -> bool {
        match (p.first(), p.len()) {
            (Some(&ENCRYPTION_INFORMATION), 17) => {
                self.ltk = p[1..17].try_into().ok();
            }
            (Some(&MASTER_IDENTIFICATION), 11) => {
                self.ediv = u16::from_le_bytes([p[1], p[2]]);
                self.rand.copy_from_slice(&p[3..11]);
                self.master = true;
            }
            (Some(&IDENTITY_INFORMATION), 17) => {
                self.irk = p[1..17].try_into().ok();
            }
            (Some(&IDENTITY_ADDRESS_INFORMATION), 8) => {
                let mut a = [0u8; 6];
                a.copy_from_slice(&p[2..8]);
                self.identity = Some((p[1], a));
            }
            (Some(&SIGNING_INFORMATION), 17) => {}
            _ => return false,
        }
        true
    }

    /// Whether everything announced in the responder's key distribution `dist` has arrived.
    pub fn complete(&self, dist: u8) -> bool {
        (dist & KEY_ENC == 0 || (self.ltk.is_some() && self.master))
            && (dist & KEY_ID == 0 || (self.irk.is_some() && self.identity.is_some()))
    }
}
