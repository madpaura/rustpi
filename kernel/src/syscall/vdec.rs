//! The hardware video decoder: `VDEC_OPEN`, `VDEC_FEED`, `VDEC_NEXT`, `VDEC_RELEASE`,
//! `VDEC_BUFFER`, `VDEC_CONTROL` (`vibe_abi::sys`; the model is `vibe_abi::vdec`).

use alloc::sync::Arc;

use vibe_abi::{VdecBuffer, VdecEvent, rights, sys, vdec};

use super::{Error, SysResult};
use crate::object::Resource;
use crate::object::vdec::VideoDecoder;
use crate::proc::usercopy::{self, Pod};
use crate::proc::{self};

// SAFETY: repr(C) structs of integers without implicit padding (sizes asserted in vibe-abi),
// so every byte is initialised and any bit pattern is valid.
unsafe impl Pod for VdecEvent {}
// SAFETY: as above.
unsafe impl Pod for VdecBuffer {}

/// Rights of a session handle.
const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;
/// Rights of a picture buffer's VMO: never writable (the decoder alone writes it).
const BUFFER_RIGHTS: u32 = rights::BASIC | rights::READ | rights::MAP;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::VDEC_OPEN => open(hv(a[0])?, a[1], a[2]),
        sys::VDEC_FEED => feed(hv(a[0])?, a[1], a[2], a[3]),
        sys::VDEC_NEXT => next(hv(a[0])?, a[1], a[2]),
        sys::VDEC_RELEASE => release(hv(a[0])?, a[1], a[2]),
        sys::VDEC_BUFFER => buffer(hv(a[0])?, a[1], a[2], a[3]),
        sys::VDEC_CONTROL => session(hv(a[0])?, rights::WRITE)?.control(a[1]).map(|()| 0),
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> Result<u32, Error> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

fn session(h: u32, r: u32) -> Result<Arc<VideoDecoder>, Error> {
    proc::current().get::<VideoDecoder>(h, r)
}

fn open(res: u32, codec: u64, flags: u64) -> SysResult {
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
    if flags != 0 {
        return Err(Error::INVALID);
    }
    if codec != vdec::CODEC_H264 {
        return Err(Error::UNSUPPORTED);
    }
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let o = crate::object::vdec::open()?;
    p.add_handle(o, RIGHTS).map(u64::from)
}

fn feed(h: u32, buf: u64, len: u64, timestamp: u64) -> SysResult {
    let o = session(h, rights::WRITE)?;
    let len = usize::try_from(len).map_err(|_| Error::INVALID)?;
    if len == 0 || len > vdec::PACKET_MAX {
        return Err(Error::INVALID);
    }
    // Fallible: a packet is up to 4 MiB of kernel heap (contiguous pages).
    let mut data = alloc::vec::Vec::new();
    data.try_reserve_exact(len).map_err(|_| Error::NO_MEMORY)?;
    data.resize(len, 0);
    usercopy::copy_from_user(&mut data, buf as usize)?;
    o.feed(data, timestamp).map(|()| 0)
}

fn next(h: u32, out: u64, len: u64) -> SysResult {
    let o = session(h, rights::READ)?;
    let size = core::mem::size_of::<VdecEvent>();
    if (len as usize) < size {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    usercopy::check_range(out as usize, size)?;
    let e = o.next()?;
    usercopy::write_user(out as usize, &e)?;
    Ok(size as u64)
}

fn release(h: u32, index: u64, ticket: u64) -> SysResult {
    let o = session(h, rights::WRITE)?;
    let index = u32::try_from(index).map_err(|_| Error::INVALID)?;
    let ticket = u32::try_from(ticket).map_err(|_| Error::INVALID)?;
    o.release(index, ticket).map(|()| 0)
}

fn buffer(h: u32, set: u64, index: u64, out: u64) -> SysResult {
    let o = session(h, rights::READ)?;
    let set = u32::try_from(set).map_err(|_| Error::NOT_FOUND)?;
    let index = u32::try_from(index).map_err(|_| Error::NOT_FOUND)?;
    usercopy::check_range(out as usize, core::mem::size_of::<VdecBuffer>())?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let (vmo, layout) = o.buffer(set, index)?;
    usercopy::write_user(out as usize, &layout)?;
    p.add_handle(vmo, BUFFER_RIGHTS).map(u64::from)
}
