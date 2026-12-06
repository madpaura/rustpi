//! Paired (bonded) devices, kept in the kernel's part of the secret store (`/data`, record
//! `sys-bt`: userspace cannot read it): each device's identity address, its long-term key with
//! EDIV/Rand, its identity resolving key, and what it is.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::BtAddr;
use vibe_bt::smp::Keys;

use crate::fs::secrets::{self, SecretBuf};
use crate::{info, warn};

const RECORD: &str = "sys-bt";
const VERSION: u8 = 1;
const ENTRY: usize = 80;
const NAME: usize = 28;

#[derive(Clone)]
pub struct Bond {
    /// The device's identity address (what it distributed, else the address it connected
    /// with).
    pub addr: BtAddr,
    pub keys: Keys,
    /// `vibe_abi::bt::KIND_*`.
    pub kind: u8,
    pub name: String,
}

/// Reads the saved bonds, waiting (bounded) for `/data`. Damaged records are dropped.
pub fn load() -> Vec<Bond> {
    let _ = crate::fs::disk::wait_data(Some(crate::time::Instant::now() + Duration::from_secs(10)));
    let Some(vol) = crate::fs::secret_volume() else {
        return Vec::new();
    };
    let Ok(rec) = secrets::read(&*vol, RECORD) else {
        return Vec::new();
    };
    let b = rec.as_slice();
    if b.len() < 2 || b[0] != VERSION || b.len() != 2 + b[1] as usize * ENTRY {
        warn!("bt: the saved pairings are damaged: ignored");
        return Vec::new();
    }
    let v: Vec<Bond> = b[2..]
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .map(|e| decode(e))
        .collect();
    info!("bt: {} paired device(s)", v.len());
    v
}

/// Writes all bonds (or removes the record when there are none).
pub fn save(bonds: &[Bond]) {
    let Some(vol) = crate::fs::secret_volume() else {
        warn!("bt: no /data: the pairing will not survive a restart");
        return;
    };
    if bonds.is_empty() {
        let _ = secrets::remove(&*vol, RECORD);
        return;
    }
    let mut rec = SecretBuf::zeroed(2 + bonds.len() * ENTRY);
    {
        let b = rec.as_mut_slice();
        b[0] = VERSION;
        b[1] = bonds.len() as u8;
        for (e, bond) in b[2..].as_chunks_mut::<ENTRY>().0.iter_mut().zip(bonds) {
            encode(bond, e);
        }
    }
    if let Err(e) = secrets::write(&*vol, RECORD, rec.as_slice()) {
        warn!("bt: saving the pairings failed: {:?}", e);
    }
}

// Entry: type 1, address 6, LTK 16, EDIV 2, Rand 8, flags 1 (bit 0: LTK, bit 1: IRK), IRK 16,
// kind 1, name length 1, name 28.
fn encode(b: &Bond, e: &mut [u8]) {
    e[0] = b.addr.addr_type;
    e[1..7].copy_from_slice(&b.addr.addr);
    e[7..23].copy_from_slice(&b.keys.ltk.unwrap_or_default());
    e[23..25].copy_from_slice(&b.keys.ediv.to_le_bytes());
    e[25..33].copy_from_slice(&b.keys.rand);
    e[33] = b.keys.ltk.is_some() as u8 | (b.keys.irk.is_some() as u8) << 1;
    e[34..50].copy_from_slice(&b.keys.irk.unwrap_or_default());
    e[50] = b.kind;
    let name = b.name.as_bytes();
    let mut n = name.len().min(NAME);
    while !b.name.is_char_boundary(n) {
        n -= 1;
    }
    e[51] = n as u8;
    e[52..52 + n].copy_from_slice(&name[..n]);
}

fn decode(e: &[u8]) -> Bond {
    let arr16 = |at: usize| -> [u8; 16] { e[at..at + 16].try_into().unwrap_or_default() };
    let mut addr = BtAddr {
        addr_type: e[0],
        ..BtAddr::default()
    };
    addr.addr.copy_from_slice(&e[1..7]);
    let mut keys = Keys {
        ltk: (e[33] & 1 != 0).then(|| arr16(7)),
        ediv: u16::from_le_bytes([e[23], e[24]]),
        irk: (e[33] & 2 != 0).then(|| arr16(34)),
        identity: Some((addr.addr_type, addr.addr)),
        master: true,
        ..Keys::default()
    };
    keys.rand.copy_from_slice(&e[25..33]);
    let n = (e[51] as usize).min(NAME);
    Bond {
        addr,
        keys,
        kind: e[50],
        name: String::from_utf8_lossy(&e[52..52 + n]).into_owned(),
    }
}
