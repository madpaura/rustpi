//! Bluetooth (`vibe_abi::sys::BT`): status, devices, scanning, pairing, forgetting.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_abi::{BtAddr, BtDevice, BtStatus, bt};

use crate::error::{Error, Result};
use crate::handle::Handle;
use crate::sys;

pub fn status() -> Result<BtStatus> {
    let mut s = BtStatus::default();
    sys::bt(
        0,
        bt::OP_STATUS,
        (&mut s as *mut BtStatus) as u64,
        core::mem::size_of::<BtStatus>(),
    )?;
    Ok(s)
}

/// Paired devices first, then those the last scan saw.
pub fn devices() -> Result<Vec<BtDevice>> {
    let mut v = alloc::vec![BtDevice::default(); 48];
    let n = sys::bt(0, bt::OP_LIST, v.as_mut_ptr() as u64, v.len())? as usize;
    v.truncate(n);
    Ok(v)
}

/// Starts (30 s) or stops a scan.
pub fn scan(res: &Handle, on: bool) -> Result<()> {
    sys::bt(res.raw(), bt::OP_SCAN, on as u64, 0).map(|_| ())
}

/// Starts pairing with `a` (progress through [`status`]).
pub fn pair(res: &Handle, a: &BtAddr) -> Result<()> {
    sys::bt(res.raw(), bt::OP_PAIR, a as *const BtAddr as u64, 8).map(|_| ())
}

pub fn forget(res: &Handle, a: &BtAddr) -> Result<()> {
    sys::bt(res.raw(), bt::OP_FORGET, a as *const BtAddr as u64, 8).map(|_| ())
}

/// `AA:BB:CC:DD:EE:FF` (as shown: most significant first).
pub fn addr_text(a: &BtAddr) -> String {
    let b = &a.addr;
    let mut s = String::new();
    let _ = write!(
        s,
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[5], b[4], b[3], b[2], b[1], b[0]
    );
    s
}

/// Parses `AA:BB:CC:DD:EE:FF` (type left 0: look it up in [`devices`]).
pub fn parse_addr(s: &str) -> Option<BtAddr> {
    let mut a = BtAddr::default();
    let mut parts = s.split(':');
    for i in (0..6).rev() {
        let p = parts.next()?;
        if p.len() != 2 {
            return None;
        }
        a.addr[i] = u8::from_str_radix(p, 16).ok()?;
    }
    parts.next().is_none().then_some(a)
}

pub fn kind_name(k: u8) -> &'static str {
    match k {
        bt::KIND_KEYBOARD => "keyboard",
        bt::KIND_MOUSE => "mouse",
        bt::KIND_INPUT => "input device",
        bt::KIND_PHONE => "phone",
        bt::KIND_COMPUTER => "computer",
        bt::KIND_AUDIO => "audio",
        bt::KIND_OTHER => "device",
        _ => "",
    }
}

pub fn reason_text(r: u32) -> &'static str {
    match r {
        bt::REASON_TIMEOUT => "no answer in time (is it in pairing mode?)",
        bt::REASON_REFUSED => "the device refused (wrong passkey?)",
        bt::REASON_NOT_HID => "not a keyboard or mouse",
        bt::REASON_DISCONNECTED => "the device disconnected",
        _ => "error",
    }
}

pub fn error_text(e: Error) -> &'static str {
    match e {
        Error::NET_DOWN => "no Bluetooth (boot with bt=on)",
        Error::ACCESS => "not permitted here (use the launcher's Bluetooth entry)",
        Error::BUSY => "a pairing is already in progress",
        _ => "failed",
    }
}
