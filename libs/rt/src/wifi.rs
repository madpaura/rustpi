//! The WiFi radio (`vibe_abi::sys::WIFI`): scan, join, leave, status.

use alloc::vec::Vec;

use vibe_abi::{WifiJoin, WifiNetwork, WifiStatus, obj, rights, wifi};

use crate::error::{Error, Result};
use crate::handle::Handle;
use crate::{start, sys};

/// The networks in range, strongest first (takes a few seconds).
pub fn scan() -> Result<Vec<WifiNetwork>> {
    let mut v = alloc::vec![WifiNetwork::default(); 64];
    let n = sys::wifi(0, wifi::OP_SCAN, v.as_mut_ptr().cast(), v.len())? as usize;
    v.truncate(n);
    Ok(v)
}

pub fn status() -> Result<WifiStatus> {
    let mut s = WifiStatus::default();
    sys::wifi(
        0,
        wifi::OP_STATUS,
        (&mut s as *mut WifiStatus).cast(),
        core::mem::size_of::<WifiStatus>(),
    )?;
    Ok(s)
}

/// Joins `ssid` with passphrase `psk` (empty: an open network); blocks until connected or
/// failed. The request buffer holding the passphrase is erased afterwards. `Ok(true)`: the
/// network was saved (joined again at every start); `Ok(false)`: connected, not saved (no
/// `/data`).
pub fn join(res: &Handle, ssid: &[u8], psk: &[u8]) -> Result<bool> {
    if ssid.is_empty() || ssid.len() > wifi::SSID_MAX || psk.len() > wifi::PSK_MAX {
        return Err(Error::INVALID);
    }
    let mut j = WifiJoin {
        ssid_len: ssid.len() as u32,
        psk_len: psk.len() as u32,
        ssid: [0; wifi::SSID_MAX],
        psk: [0; wifi::PSK_MAX],
    };
    j.ssid[..ssid.len()].copy_from_slice(ssid);
    j.psk[..psk.len()].copy_from_slice(psk);
    let r = sys::wifi(
        res.raw(),
        wifi::OP_JOIN,
        (&mut j as *mut WifiJoin).cast(),
        core::mem::size_of::<WifiJoin>(),
    );
    for b in j.psk.iter_mut() {
        // SAFETY: a valid, aligned byte of `j`; volatile so the erasure is not optimised away.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    r.map(|v| v & wifi::JOINED_SAVED != 0)
}

/// Disconnects; the saved network stays (joined again at the next start).
pub fn leave(res: &Handle) -> Result<()> {
    sys::wifi(res.raw(), wifi::OP_LEAVE, core::ptr::null_mut(), 0).map(|_| ())
}

/// Switches the radio on or off (remembered across restarts; on joins the saved network in
/// the background). Returns at once: the net watch reports the change.
pub fn set_power(res: &Handle, on: bool) -> Result<()> {
    sys::wifi(res.raw(), wifi::OP_POWER, core::ptr::null_mut(), on as usize).map(|_| ())
}

/// Disconnects and deletes the saved network.
pub fn forget(res: &Handle) -> Result<()> {
    sys::wifi(res.raw(), wifi::OP_FORGET, core::ptr::null_mut(), 0).map(|_| ())
}

/// Rights of the launcher's `network` capability: a resource reduced to network
/// administration.
pub const ADMIN_RIGHTS: u32 = rights::BASIC | rights::NET_ADMIN;

/// For a launcher that starts one program (the terminal): takes the startup resource carrying
/// exactly [`ADMIN_RIGHTS`] to move it into that program. Any other resource is left alone.
pub fn take_admin_for_launch() -> Option<Handle> {
    let i = (0..start::startup_handle_count().min(32)).find(|&i| {
        start::startup_handle_type(i) == Some(obj::RESOURCE)
            && start::startup_handle_rights(i) == Some(ADMIN_RIGHTS)
    })?;
    start::take_startup_handle(i)
}

/// What a failed join means, for messages.
pub fn error_text(e: Error) -> &'static str {
    match e {
        Error::NOT_FOUND => "network not found",
        Error::ACCESS => "authentication failed (wrong password?) or not permitted",
        Error::TIMED_OUT => "timed out",
        Error::UNSUPPORTED => "this network's security is not supported (WPA3 / enterprise)",
        Error::NET_DOWN => "no WiFi hardware",
        Error::INVALID => "invalid network name or password",
        Error::BUSY => "the radio is busy",
        Error::BAD_STATE => "WiFi is off",
        _ => "WiFi error",
    }
}
