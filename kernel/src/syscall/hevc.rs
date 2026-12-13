//! H.265 decoding on the Raspberry Pi 4: `HEVC_OPEN`, `HEVC_DECODE` (`vibe_abi::sys`).

use vibe_abi::{hevc as abi, rights, sys};

use super::{Error, SysResult};
use crate::drivers::hevc_dec::{self, Buffer, Decoder, Job};
use crate::object::Resource;
use crate::object::vmo::Vmo;
use crate::proc::{self, usercopy};

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    let h = |v: u64| u32::try_from(v).map_err(|_| Error::BAD_HANDLE);
    match nr {
        sys::HEVC_OPEN => open(h(a[0])?),
        sys::HEVC_DECODE => decode(h(a[0])?, a[1]),
        _ => Err(Error::NOSYS),
    }
}

fn map_err(e: hevc_dec::Error) -> Error {
    match e {
        hevc_dec::Error::Busy => Error::BUSY,
        hevc_dec::Error::Invalid => Error::INVALID,
        hevc_dec::Error::TooSmall => Error::BUFFER_TOO_SMALL,
        hevc_dec::Error::NoMemory => Error::NO_MEMORY,
        hevc_dec::Error::Decode => Error::IO,
        hevc_dec::Error::TimedOut => Error::TIMED_OUT,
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
    if hevc_dec::get().is_none() {
        return Err(Error::UNSUPPORTED);
    }
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let d = Decoder::open().map_err(map_err)?;
    p.add_handle(d, rights::BASIC | rights::WRITE)
        .map(u64::from)
}

/// The `VC_BUFFER` under VMO handle `h`.
fn buffer(h: u32) -> Result<Buffer, Error> {
    let vmo = proc::current().get::<Vmo>(h, rights::READ | rights::WRITE)?;
    let b = crate::drivers::vcsm::lookup(crate::object::KernelObject::koid(&*vmo))
        .ok_or(Error::WRONG_TYPE)?;
    Ok(Buffer {
        base: b.phys_base(),
        size: b.size() as u64,
    })
}

fn decode(h: u32, job: u64) -> SysResult {
    let d = proc::current().get::<Decoder>(h, rights::WRITE)?;
    let params: abi::Job = usercopy::read_user(job as usize)?;
    if params.cmd_count == 0 || params.cmd_count > abi::CMDS_MAX {
        return Err(Error::INVALID);
    }
    let mut cmds = alloc::vec::Vec::new();
    cmds.try_reserve_exact(params.cmd_count as usize)
        .map_err(|_| Error::NO_MEMORY)?;
    cmds.resize(params.cmd_count as usize, abi::Cmd::default());
    usercopy::copy_from_user(
        usercopy::slice_bytes_mut(&mut cmds[..]),
        params.cmds as usize,
    )?;
    let opt = |h: u32| {
        if h == 0 {
            Ok(None)
        } else {
            buffer(h).map(Some)
        }
    };
    let mut refs = [None; 16];
    for (r, &h) in refs.iter_mut().zip(&params.refs) {
        *r = opt(h)?;
    }
    let job = Job {
        cmds: &cmds,
        bitstream: buffer(params.bitstream)?,
        output: buffer(params.output)?,
        col: opt(params.col)?,
        refs,
        params,
    };
    d.block.decode(&job).map_err(map_err).map(|()| 0)
}
