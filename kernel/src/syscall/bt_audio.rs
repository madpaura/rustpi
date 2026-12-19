//! The Bluetooth audio output: `BT_AUDIO_OPEN`, `BT_AUDIO_INFO`, `BT_AUDIO_WRITE`,
//! `BT_AUDIO_CONTROL` (`vibe_abi::sys`; the shared state is `drivers::bt::audio`).

use alloc::vec::Vec;

use vibe_abi::{BtAudioInfo, bt_audio as abi, rights, sys};

use super::{Error, SysResult};
use crate::drivers::bt::{self, audio::BtAudio};
use crate::object::Resource;
use crate::proc::usercopy::{self, Pod};
use crate::proc;

// SAFETY: a `#[repr(C)]` struct of plain integers and arrays of them, no padding left
// uninitialised (explicit `_pad`/`_reserved` fields): any bit pattern is valid.
unsafe impl Pod for BtAudioInfo {}

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    let h = |v: u64| u32::try_from(v).map_err(|_| Error::BAD_HANDLE);
    match nr {
        sys::BT_AUDIO_OPEN => open(h(a[0])?),
        sys::BT_AUDIO_INFO => info(h(a[0])?, a[1]),
        sys::BT_AUDIO_WRITE => write(h(a[0])?, a[1], a[2], a[3]),
        sys::BT_AUDIO_CONTROL => control(h(a[0])?, a[1]),
        _ => Err(Error::NOSYS),
    }
}

fn open(res: u32) -> SysResult {
    let p = proc::current();
    let (is_resource, r) = p.with_handles(|t| {
        t.get(res).map(|e| {
            (
                crate::object::downcast_ref::<Resource>(&e.obj).is_some(),
                e.rights,
            )
        })
    })?;
    if !is_resource {
        return Err(Error::WRONG_TYPE);
    }
    if r & rights::MEDIA == 0 {
        return Err(Error::ACCESS);
    }
    if !bt::present() {
        return Err(Error::NET_DOWN);
    }
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let o = BtAudio::open().ok_or(Error::BUSY)?;
    p.add_handle(o, rights::BASIC | rights::READ | rights::WRITE)
        .map(u64::from)
}

fn info(h: u32, out: u64) -> SysResult {
    let o = proc::current().get::<BtAudio>(h, rights::READ)?;
    o.clear_signaled();
    usercopy::write_user(out as usize, &bt::audio::info())?;
    Ok(0)
}

fn write(h: u32, generation: u64, ptr: u64, len: u64) -> SysResult {
    let _o = proc::current().get::<BtAudio>(h, rights::WRITE)?;
    let len = (len as usize).min(abi::QUEUE_BYTES as usize);
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| Error::NO_MEMORY)?;
    buf.resize(len, 0);
    usercopy::copy_from_user(&mut buf, ptr as usize)?;
    bt::audio::write(generation as u32, &buf).map(|n| n as u64)
}

fn control(h: u32, op: u64) -> SysResult {
    let _o = proc::current().get::<BtAudio>(h, rights::WRITE)?;
    bt::audio::control(op as u32).map(|_| 0)
}
