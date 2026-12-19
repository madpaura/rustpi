//! Display, input and wall-clock syscalls (`vibe_abi::sys` 100..=127).

use alloc::vec;
use core::mem::size_of;

use vibe_abi::{
    DisplayInfo, DisplayRect, InputDeviceInfo, InputQueueInfo, display as dabi, input as iabi,
    rights, sys,
};

use super::SysResult;
use crate::drivers::display::Rect;
use crate::drivers::input::InputEvent;
use crate::drivers::rtc;
use crate::object::display::Display;
use crate::object::input_queue::{self, InputQueueObj};
use crate::object::{Error, KResult};
use crate::proc::usercopy::{
    check_range, copy_from_user, copy_to_user, slice_bytes, slice_bytes_mut, write_user,
};
use crate::proc::{self, usercopy};

/// Rights of the framebuffer VMO without / with the display handle's `WRITE`.
const FB_RIGHTS: u32 = rights::BASIC | rights::READ | rights::MAP;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::DISPLAY_INFO => display_info(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_FRAMEBUFFER => display_framebuffer(hv(a[0])?, a[1]),
        sys::DISPLAY_PRESENT => display_present(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_SET_CURSOR => display_set_cursor(hv(a[0])?, a[1], a[2], a[3]),
        sys::DISPLAY_MOVE_CURSOR => display_move_cursor(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_HIDE_CURSOR => {
            let d = display(hv(a[0])?, rights::WRITE)?;
            d.hide_cursor(proc::current().pid())?;
            Ok(0)
        }
        sys::DISPLAY_TRACK_CURSOR => display_track_cursor(hv(a[0])?, a[1]),
        sys::DISPLAY_SET_MODE => display_set_mode(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_MODES => display_modes(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_VIDEO => display_video(hv(a[0])?, a[1], a[2]),
        sys::DISPLAY_OUTPUT => display_output(hv(a[0])?, a[1]),
        sys::INPUT_READ => input_read(hv(a[0])?, a[1], a[2]),
        sys::INPUT_DEVICES => input_devices(hv(a[0])?, a[1], a[2]),
        sys::INPUT_INFO => input_info(hv(a[0])?, a[1], a[2]),
        sys::CLOCK_WALL => rtc::wall_ns().ok_or(Error::UNSUPPORTED),
        sys::CLOCK_SET => {
            let p = proc::current();
            p.get::<crate::object::Resource>(hv(a[0])?, vibe_abi::rights::MANAGE)?;
            drop(p);
            // The step goes out through a pointer: a clock set back gives a negative step, which
            // as the result would read as an error code (`ntp` then gave up its hourly checks).
            let step = rtc::set_wall(a[1])?;
            if a[2] != 0 {
                write_user(a[2] as usize, &(step as u64))?;
            }
            Ok(0)
        }
        _ => Err(Error::NOSYS),
    }
}

fn hv(v: u64) -> KResult<u32> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

fn display(h: u32, r: u32) -> KResult<alloc::sync::Arc<Display>> {
    proc::current().get::<Display>(h, r)
}

fn display_info(h: u32, buf: u64, len: u64) -> SysResult {
    let d = display(h, rights::READ)?;
    if (len as usize) < size_of::<DisplayInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    check_range(buf as usize, size_of::<DisplayInfo>())?;
    write_user(buf as usize, &d.info())?;
    Ok(size_of::<DisplayInfo>() as u64)
}

fn display_framebuffer(h: u32, cache: u64) -> SysResult {
    let p = proc::current();
    let e = p.handle(h)?;
    let d = crate::object::downcast::<Display>(e.obj.clone()).ok_or(Error::WRONG_TYPE)?;
    e.require(rights::MAP)?;
    let cache = u32::try_from(cache).map_err(|_| Error::INVALID)?;
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let vmo = d.framebuffer_vmo(cache)?;
    let r = FB_RIGHTS | (e.rights & rights::WRITE);
    p.add_handle(vmo, r).map(u64::from)
}

fn display_output(h: u32, index: u64) -> SysResult {
    let p = proc::current();
    let e = p.handle(h)?;
    crate::object::downcast::<Display>(e.obj.clone()).ok_or(Error::WRONG_TYPE)?;
    let i = usize::try_from(index).map_err(|_| Error::NOT_FOUND)?;
    let d = crate::object::display::get_nth(i).ok_or(Error::NOT_FOUND)?;
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    p.add_handle(d, e.rights).map(u64::from)
}

fn display_present(h: u32, rects: u64, n: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let n = n as usize;
    if n > dabi::RECTS_MAX {
        return Err(Error::INVALID);
    }
    let mut raw = vec![DisplayRect::default(); n];
    copy_from_user(slice_bytes_mut(&mut raw), rects as usize)?;
    let rs: alloc::vec::Vec<Rect> = raw.iter().map(|r| Rect::new(r.x, r.y, r.w, r.h)).collect();
    d.present(&rs, proc::current().pid())
}

fn display_set_cursor(h: u32, image: u64, hot_x: u64, hot_y: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let cs = dabi::CURSOR_SIZE as u64;
    if hot_x >= cs || hot_y >= cs {
        return Err(Error::INVALID);
    }
    let mut img = vec![0u32; (dabi::CURSOR_SIZE * dabi::CURSOR_SIZE) as usize];
    copy_from_user(slice_bytes_mut(&mut img), image as usize)?;
    d.set_cursor(&img, hot_x as u32, hot_y as u32, proc::current().pid())?;
    Ok(0)
}

fn display_move_cursor(h: u32, x: u64, y: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    // Coordinates are i32 in registers; anything outside the screen is clamped.
    d.move_cursor(x as i32 as i64, y as i32 as i64, proc::current().pid())?;
    Ok(0)
}

fn display_track_cursor(h: u32, enable: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let on = match enable {
        0 => false,
        1 => true,
        _ => return Err(Error::INVALID),
    };
    Ok(d.track(on, proc::current().pid())? as u64)
}

fn display_set_mode(h: u32, w: u64, hgt: u64) -> SysResult {
    let d = display(h, rights::MANAGE)?;
    let (w, hgt) = (
        u32::try_from(w).map_err(|_| Error::INVALID)?,
        u32::try_from(hgt).map_err(|_| Error::INVALID)?,
    );
    d.set_mode(w, hgt)?;
    Ok(0)
}

fn display_modes(h: u32, out: u64, cap: u64) -> SysResult {
    let d = display(h, rights::READ)?;
    let cap = cap as usize;
    if cap > dabi::MODES_MAX {
        return Err(Error::INVALID);
    }
    let modes = d.modes();
    let n = modes.len().min(dabi::MODES_MAX);
    for (i, m) in modes.iter().take(n.min(cap)).enumerate() {
        write_user(
            out as usize + i * core::mem::size_of::<vibe_abi::DisplayMode>(),
            m,
        )?;
    }
    Ok(n as u64)
}

fn display_video(h: u32, planes: u64, n: u64) -> SysResult {
    let d = display(h, rights::WRITE)?;
    let n = n as usize;
    if n > dabi::VIDEO_PLANES_MAX {
        return Err(Error::INVALID);
    }
    // On the heap: a full list is a few KiB.
    let mut raw = alloc::vec![vibe_abi::VideoPlane::default(); n];
    copy_from_user(slice_bytes_mut(&mut raw[..]), planes as usize)?;
    // Each display's plane reads one kind of memory: the VMOs are looked up as that kind.
    let kind = d.video_memory().ok_or(Error::UNSUPPORTED)?;
    let mut pics = alloc::vec::Vec::with_capacity(n);
    for v in &raw[..n] {
        let vmo = proc::current().get::<crate::object::vmo::Vmo>(v.vmo, rights::READ)?;
        let buffer = picture_memory(vmo, kind).ok_or(Error::WRONG_TYPE)?;
        pics.push(video_picture(v, buffer).ok_or(Error::INVALID)?);
    }
    d.set_video(pics).map(|shown| shown as u64)
}

/// The memory behind `vmo` as a display of `kind` reads it: a `VC_BUFFER`, or physically
/// contiguous pages (kept alive by the VMO).
fn picture_memory(
    vmo: alloc::sync::Arc<crate::object::vmo::Vmo>,
    kind: crate::drivers::display::MemoryKind,
) -> Option<crate::drivers::display::PictureMemory> {
    use crate::drivers::display::{ContiguousMemory, MemoryKind, PictureMemory};
    match kind {
        MemoryKind::Vc => {
            crate::drivers::vcsm::lookup(crate::object::KernelObject::koid(&*vmo))
                .map(PictureMemory::Vc)
        }
        MemoryKind::Contiguous => {
            let (base, size) = vmo.contiguous()?;
            Some(PictureMemory::Contiguous(ContiguousMemory {
                base,
                size,
                owner: vmo,
            }))
        }
    }
}

/// Checks a `VideoPlane` against its buffer: I420 or NV12 (even sizes) or ARGB, every plane's
/// rows inside.
fn video_picture(
    v: &vibe_abi::VideoPlane,
    buffer: crate::drivers::display::PictureMemory,
) -> Option<crate::drivers::display::VideoPicture> {
    let known = dabi::VIDEO_BT709 | dabi::VIDEO_ABOVE | dabi::VIDEO_FADE_MASK;
    if v.flags & !known != 0 {
        return None;
    }
    if v.format == dabi::VIDEO_ARGB {
        return argb_picture(v, buffer);
    }
    if v.format == dabi::VIDEO_SAND8 || v.format == dabi::VIDEO_SAND10 {
        return sand_picture(v, buffer);
    }
    // Video (I420 or NV12, checked below) stays under the framebuffer, unfaded.
    if v.flags & !dabi::VIDEO_BT709 != 0 {
        return None;
    }
    let (w, h) = (v.width, v.height);
    let even = |x: u32| x.is_multiple_of(2);
    if w == 0 || h == 0 || w > 4096 || h > 4096 || !even(w) || !even(h) {
        return None;
    }
    // Each plane's bytes per row and rows.
    let planes: &[(u32, u32)] = match v.format {
        dabi::VIDEO_I420 => &[(w, h), (w / 2, h / 2), (w / 2, h / 2)],
        dabi::VIDEO_NV12 => {
            if v.offsets[2] != 0 || v.pitches[2] != 0 {
                return None;
            }
            &[(w, h), (w, h / 2)]
        }
        _ => return None,
    };
    let size = buffer.size() as u64;
    for (i, &(pw, ph)) in planes.iter().enumerate() {
        let (off, pitch) = (v.offsets[i] as u64, v.pitches[i] as u64);
        if pitch < pw as u64 || pitch > 0xffff || off + pitch * (ph as u64 - 1) + pw as u64 > size {
            return None;
        }
    }
    let r = |d: DisplayRect| Rect::new(d.x, d.y, d.w, d.h);
    let (src, dst) = (r(v.src), r(v.dst));
    let src_ok = !src.is_empty()
        && even(src.x)
        && even(src.y)
        && even(src.w)
        && even(src.h)
        && src.right() <= w
        && src.bottom() <= h;
    if !src_ok || dst.w < 4 || dst.h < 4 || dst.right() > 4096 || dst.bottom() > 4096 {
        return None;
    }
    Some(crate::drivers::display::VideoPicture {
        buffer,
        format: v.format,
        bt709: v.flags & dabi::VIDEO_BT709 != 0,
        argb: false,
        sand: 0,
        above: false,
        alpha: 255,
        width: w,
        height: h,
        offsets: v.offsets,
        pitches: v.pitches,
        src,
        dst,
    })
}

/// Checks a SAND `VideoPlane` (the HEVC block's pictures): every column's rows inside the
/// buffer, the chroma rows after the luma ones within a column.
fn sand_picture(
    v: &vibe_abi::VideoPlane,
    buffer: crate::drivers::display::PictureMemory,
) -> Option<crate::drivers::display::VideoPicture> {
    if v.flags & !dabi::VIDEO_BT709 != 0 {
        return None;
    }
    let ten = v.format == dabi::VIDEO_SAND10;
    let (w, h) = (v.width, v.height);
    let even = |x: u32| x.is_multiple_of(2);
    if w == 0 || h == 0 || w > 4096 || h > 4096 || !even(w) || !even(h) {
        return None;
    }
    let col_h = v.pitches[0];
    let (y_off, c_off) = (v.offsets[0], v.offsets[1]);
    let row = |off: u32| off.is_multiple_of(128) && off / 128 < col_h;
    if col_h == 0 || col_h > 0xffff || !row(y_off) || !row(c_off) {
        return None;
    }
    // Luma rows y_off/128 .. +h, chroma rows c_off/128 .. +h/2, in that order.
    if y_off / 128 + h > c_off / 128 || c_off / 128 + h / 2 > col_h {
        return None;
    }
    let per_col = if ten { 96 } else { 128 };
    let cols = w.div_ceil(per_col) as u64;
    if cols * col_h as u64 * 128 > buffer.size() as u64 {
        return None;
    }
    let r = |d: DisplayRect| Rect::new(d.x, d.y, d.w, d.h);
    let (src, dst) = (r(v.src), r(v.dst));
    let x_ok = if ten {
        src.x.is_multiple_of(12)
    } else {
        even(src.x)
    };
    let src_ok = !src.is_empty()
        && x_ok
        && even(src.y)
        && even(src.w)
        && even(src.h)
        && src.right() <= w
        && src.bottom() <= h;
    if !src_ok || dst.w < 4 || dst.h < 4 || dst.right() > 4096 || dst.bottom() > 4096 {
        return None;
    }
    Some(crate::drivers::display::VideoPicture {
        buffer,
        format: v.format,
        bt709: v.flags & dabi::VIDEO_BT709 != 0,
        argb: false,
        sand: if ten { 10 } else { 8 },
        above: false,
        alpha: 255,
        width: w,
        height: h,
        offsets: [y_off, c_off, 0],
        pitches: [col_h, col_h, 0],
        src,
        dst,
    })
}

/// Checks an ARGB `VideoPlane` (an animating window): one plane, its rows inside the buffer,
/// 4-byte aligned; any part of it shown anywhere on screen.
fn argb_picture(
    v: &vibe_abi::VideoPlane,
    buffer: crate::drivers::display::PictureMemory,
) -> Option<crate::drivers::display::VideoPicture> {
    let (w, h) = (v.width, v.height);
    if w == 0 || h == 0 || w > 4096 || h > 4096 || v.flags & dabi::VIDEO_BT709 != 0 {
        return None;
    }
    let (off, pitch) = (v.offsets[0] as u64, v.pitches[0] as u64);
    let size = buffer.size() as u64;
    if off % 4 != 0
        || pitch % 4 != 0
        || pitch < w as u64 * 4
        || pitch > 0xffff
        || off + pitch * (h as u64 - 1) + w as u64 * 4 > size
    {
        return None;
    }
    let r = |d: DisplayRect| Rect::new(d.x, d.y, d.w, d.h);
    let (src, dst) = (r(v.src), r(v.dst));
    if src.is_empty() || src.right() > w || src.bottom() > h {
        return None;
    }
    if dst.w < 1 || dst.h < 1 || dst.right() > 4096 || dst.bottom() > 4096 {
        return None;
    }
    let fade = (v.flags & dabi::VIDEO_FADE_MASK) >> dabi::VIDEO_FADE_SHIFT;
    Some(crate::drivers::display::VideoPicture {
        buffer,
        format: dabi::VIDEO_ARGB,
        bt709: false,
        argb: true,
        sand: 0,
        above: v.flags & dabi::VIDEO_ABOVE != 0,
        alpha: 255 - fade as u8,
        width: w,
        height: h,
        offsets: [v.offsets[0], 0, 0],
        pitches: [v.pitches[0], 0, 0],
        src,
        dst,
    })
}

fn input_queue(h: u32) -> KResult<alloc::sync::Arc<InputQueueObj>> {
    proc::current().get::<InputQueueObj>(h, rights::READ)
}

fn input_read(h: u32, buf: u64, cap: u64) -> SysResult {
    let q = input_queue(h)?;
    let cap = cap as usize;
    if cap == 0 || cap > iabi::READ_MAX {
        return Err(Error::INVALID);
    }
    check_range(buf as usize, cap * size_of::<vibe_abi::InputEvent>())?;
    let mut tmp = vec![InputEvent::default(); cap.min(256)];
    let mut out = vec![vibe_abi::InputEvent::default(); cap.min(256)];
    // Fault on a bad buffer *before* dequeuing anything, so no event is lost to it.
    let mut probed = 0;
    while probed < cap {
        let k = (cap - probed).min(out.len());
        copy_to_user(
            buf as usize + probed * size_of::<vibe_abi::InputEvent>(),
            slice_bytes(&out[..k]),
        )?;
        probed += k;
    }
    let mut done = 0;
    // Chunks of 256 keep the kernel buffer small; stop at the first short read.
    while done < cap {
        let want = (cap - done).min(tmp.len());
        let n = match q.read(&mut tmp[..want]) {
            Ok(n) => n,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        };
        for (o, e) in out.iter_mut().zip(&tmp[..n]) {
            *o = input_queue::to_abi(e);
        }
        let at = buf as usize + done * size_of::<vibe_abi::InputEvent>();
        // Only fails if another thread unmapped the buffer meanwhile: its own fault.
        copy_to_user(at, slice_bytes(&out[..n]))?;
        done += n;
        if n < want {
            break;
        }
    }
    Ok(done as u64)
}

fn input_devices(h: u32, buf: u64, cap: u64) -> SysResult {
    let _q = input_queue(h)?;
    let all = input_queue::device_infos();
    let cap = (cap as usize).min(all.len());
    check_range(buf as usize, cap * size_of::<InputDeviceInfo>())?;
    copy_to_user(buf as usize, slice_bytes(&all[..cap]))?;
    Ok(all.len() as u64)
}

fn input_info(h: u32, buf: u64, len: u64) -> SysResult {
    let q = input_queue(h)?;
    if (len as usize) < size_of::<InputQueueInfo>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    usercopy::write_user(buf as usize, &q.info())?;
    Ok(size_of::<InputQueueInfo>() as u64)
}
