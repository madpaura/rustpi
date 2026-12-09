//! VideoCore services: `VC_OPEN`, `VC_SEND`, `VC_RECV`, `VC_BULK` (`vibe_abi::sys`).

use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{rights, sys, vc as vabi};

use super::{Error, SysResult};
use crate::drivers::vchiq;
use crate::mm::{PAGE_SIZE, PhysAddr};
use crate::object::Resource;
use crate::object::vc_service::VcService;
use crate::object::vmo::Vmo;
use crate::proc::{self, usercopy};

/// Rights of a service handle.
const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::VC_OPEN => open(hv(a[0])?, a[1], a[2]),
        sys::VC_SEND => send(hv(a[0])?, a[1], a[2]),
        sys::VC_RECV => recv(hv(a[0])?, a[1], a[2]),
        sys::VC_BULK => bulk(hv(a[0])?, a[1], hv(a[2])?, a[3], a[4]),
        sys::VC_BUFFER => buffer(hv(a[0])?, a[1], a[2]),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

fn map_err(e: vchiq::Error) -> Error {
    match e {
        vchiq::Error::Absent => Error::UNSUPPORTED,
        vchiq::Error::Timeout => Error::TIMED_OUT,
        vchiq::Error::Refused => Error::IO,
        vchiq::Error::Invalid => Error::INVALID,
        vchiq::Error::NoMemory => Error::NO_MEMORY,
    }
}

fn open(res: u32, fourcc: u64, versions: u64) -> SysResult {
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
    let fourcc = u32::try_from(fourcc).map_err(|_| Error::INVALID)?;
    let v = vchiq::get().ok_or(Error::UNSUPPORTED)?;
    // The audio service drives the headphone jack with the PWM block: not while a program has
    // a PWM channel. Counted first, checked second (PWM_OPEN does the same the other way).
    let audio = fourcc == crate::object::vc_service::AUDIO_FOURCC;
    if audio {
        crate::object::vc_service::audio_opening();
        if crate::drivers::bcm2835_pwm::in_use() {
            crate::object::vc_service::audio_closed();
            return Err(Error::BUSY);
        }
    }
    let svc = match v.open(fourcc, versions as u16, (versions >> 16) as u16) {
        Ok(s) => s,
        Err(e) => {
            if audio {
                crate::object::vc_service::audio_closed();
            }
            return Err(map_err(e));
        }
    };
    let o = VcService::new(svc, audio);
    p.add_handle(o, RIGHTS).map(u64::from)
}

/// Checks that `res` is a resource handle with `MEDIA`.
fn media(res: u32) -> Result<(), Error> {
    let (is_resource, r) = proc::current().with_handles(|t| {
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
    Ok(())
}

fn buffer(res: u32, size: u64, out: u64) -> SysResult {
    media(res)?;
    let size = usize::try_from(size).map_err(|_| Error::INVALID)?;
    if size == 0 || size > vabi::BUFFER_MAX {
        return Err(Error::INVALID);
    }
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    vchiq::get().ok_or(Error::UNSUPPORTED)?;
    let buf = crate::drivers::vcsm::alloc(size, "vibe").ok_or(Error::NO_MEMORY)?;
    usercopy::write_user(out as usize, &buf.vc_handle)?;
    let len = buf.size();
    let src: Arc<dyn crate::object::vmo::PageSource> = buf.clone();
    let vmo = Vmo::new_source(src, len, crate::mm::MapFlags::UNCACHED);
    crate::drivers::vcsm::register(crate::object::KernelObject::koid(&*vmo), &buf);
    p.add_handle(
        vmo,
        rights::BASIC | rights::READ | rights::WRITE | rights::MAP,
    )
    .map(u64::from)
}

fn service(h: u32, r: u32) -> Result<Arc<VcService>, Error> {
    proc::current().get::<VcService>(h, r)
}

fn send(h: u32, buf: u64, len: u64) -> SysResult {
    let o = service(h, rights::WRITE)?;
    let len = len as usize;
    if len > vabi::MSG_MAX {
        return Err(Error::INVALID);
    }
    let mut data = alloc::vec![0u8; len];
    usercopy::copy_from_user(&mut data, buf as usize)?;
    let v = vchiq::get().ok_or(Error::UNSUPPORTED)?;
    v.send(&o.svc, &data).map_err(map_err)?;
    Ok(0)
}

fn recv(h: u32, buf: u64, cap: u64) -> SysResult {
    let o = service(h, rights::READ)?;
    let Some(m) = o.svc.recv() else {
        o.refresh();
        return Err(if o.svc.is_closed() {
            Error::PEER_CLOSED
        } else {
            Error::SHOULD_WAIT
        });
    };
    if m.len() > cap as usize {
        o.svc.unrecv(m);
        return Err(Error::BUFFER_TOO_SMALL);
    }
    let r = usercopy::copy_to_user(buf as usize, &m);
    o.refresh();
    r.map(|()| m.len() as u64)
}

fn bulk(h: u32, dir: u64, vmo_h: u32, offset: u64, len: u64) -> SysResult {
    let transmit = match dir {
        vabi::BULK_TRANSMIT => true,
        vabi::BULK_RECEIVE => false,
        _ => return Err(Error::INVALID),
    };
    let need = if transmit {
        rights::WRITE
    } else {
        rights::READ
    };
    let o = service(h, need)?;
    let p = proc::current();
    // Receiving writes into the VMO, transmitting reads it.
    let vmo = p.get::<Vmo>(
        vmo_h,
        if transmit {
            rights::READ
        } else {
            rights::WRITE
        },
    )?;
    drop(p);
    if vmo.is_physical() {
        return Err(Error::WRONG_TYPE);
    }
    let (offset, len) = (offset as usize, len as usize);
    if len == 0 || len > vabi::BULK_MAX || offset.checked_add(len).is_none_or(|e| e > vmo.size()) {
        return Err(Error::INVALID);
    }
    // The pages, committed, grouped into physically contiguous runs. The VMO handle held here
    // keeps them for the transfer (anonymous VMOs never give pages back while alive).
    let first = offset / PAGE_SIZE;
    let last = (offset + len - 1) / PAGE_SIZE;
    let mut runs: Vec<(PhysAddr, usize)> = Vec::new();
    for i in first..=last {
        let pa = vmo.page(i)?;
        match runs.last_mut() {
            Some((start, n)) if start.add(*n * PAGE_SIZE) == pa => *n += 1,
            _ => runs.push((pa, 1)),
        }
    }
    let v = vchiq::get().ok_or(Error::UNSUPPORTED)?;
    let moved = v
        .bulk(&o.svc, transmit, &runs, offset % PAGE_SIZE, len)
        .map_err(map_err)?;
    Ok(moved as u64)
}
