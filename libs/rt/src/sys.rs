//! Raw system calls: one thin `unsafe`-free function per syscall (pointers are passed as
//! integers; the kernel validates them). Prefer the typed wrappers in the other modules.

use core::arch::asm;

use vibe_abi::sys;

use crate::error::{Error, Result};

#[inline(always)]
fn raw(n: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let r: i64;
    // SAFETY: `svc #0` enters the kernel, which validates every argument (bad pointers give
    // FAULT) and preserves every register but x0.
    unsafe {
        asm!("svc #0",
             inlateout("x0") a0 => r, in("x1") a1, in("x2") a2, in("x3") a3, in("x4") a4,
             in("x5") a5, in("x8") n, options(nostack));
    }
    r
}

#[inline(always)]
fn ret(r: i64) -> Result<u64> {
    if r < 0 { Err(Error(-r)) } else { Ok(r as u64) }
}

/// Raw syscall returning the unprocessed result (tests use it to pass hostile arguments).
#[inline(always)]
pub fn syscall(n: u64, a: [u64; 6]) -> i64 {
    raw(n, a[0], a[1], a[2], a[3], a[4], a[5])
}

pub fn nop() -> i64 {
    raw(sys::NOP, 0, 0, 0, 0, 0, 0)
}

pub fn debug_write(b: &[u8]) -> Result<u64> {
    ret(raw(
        sys::DEBUG_WRITE,
        b.as_ptr() as u64,
        b.len() as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn clock_get() -> u64 {
    raw(sys::CLOCK_GET, 0, 0, 0, 0, 0, 0) as u64
}

pub fn handle_close(h: u32) -> Result<u64> {
    ret(raw(sys::HANDLE_CLOSE, h as u64, 0, 0, 0, 0, 0))
}

pub fn handle_duplicate(h: u32, rights: u32) -> Result<u32> {
    ret(raw(
        sys::HANDLE_DUPLICATE,
        h as u64,
        rights as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn object_info(h: u32, topic: u32, buf: *mut u8, len: usize) -> Result<u64> {
    ret(raw(
        sys::OBJECT_INFO,
        h as u64,
        topic as u64,
        buf as u64,
        len as u64,
        0,
        0,
    ))
}

pub fn object_wait_many(
    items: *mut vibe_abi::WaitItem,
    count: usize,
    deadline: u64,
) -> Result<u64> {
    ret(raw(
        sys::OBJECT_WAIT_MANY,
        items as u64,
        count as u64,
        deadline,
        0,
        0,
        0,
    ))
}

pub fn process_spawn(args: &vibe_abi::SpawnArgs) -> Result<u32> {
    ret(raw(
        sys::PROCESS_SPAWN,
        args as *const _ as u64,
        0,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn process_exit(code: i64) -> ! {
    raw(sys::PROCESS_EXIT, code as u64, 0, 0, 0, 0, 0);
    unreachable_exit()
}

pub fn process_kill(h: u32) -> Result<u64> {
    ret(raw(sys::PROCESS_KILL, h as u64, 0, 0, 0, 0, 0))
}

pub fn process_open(resource: u32, pid: u64, rights: u32) -> Result<u32> {
    ret(raw(
        sys::PROCESS_OPEN,
        resource as u64,
        pid,
        rights as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn thread_create(entry: u64, sp: u64, arg: u64, cpu: u32) -> Result<u32> {
    ret(raw(sys::THREAD_CREATE, entry, sp, arg, cpu as u64, 0, 0)).map(|v| v as u32)
}

pub fn thread_exit(code: i64, unmap_addr: usize, unmap_len: usize) -> ! {
    raw(
        sys::THREAD_EXIT,
        code as u64,
        unmap_addr as u64,
        unmap_len as u64,
        0,
        0,
        0,
    );
    unreachable_exit()
}

pub fn thread_yield() {
    raw(sys::THREAD_YIELD, 0, 0, 0, 0, 0, 0);
}

pub fn vmo_create(size: usize) -> Result<u32> {
    ret(raw(sys::VMO_CREATE, size as u64, 0, 0, 0, 0, 0)).map(|v| v as u32)
}

pub fn vm_map(vmo: u32, offset: usize, len: usize, flags: u32, addr: usize) -> Result<usize> {
    ret(raw(
        sys::VM_MAP,
        vmo as u64,
        offset as u64,
        len as u64,
        flags as u64,
        addr as u64,
        0,
    ))
    .map(|v| v as usize)
}

pub fn vm_unmap(addr: usize, len: usize) -> Result<u64> {
    ret(raw(sys::VM_UNMAP, addr as u64, len as u64, 0, 0, 0, 0))
}

pub fn vm_protect(addr: usize, len: usize, flags: u32) -> Result<u64> {
    ret(raw(
        sys::VM_PROTECT,
        addr as u64,
        len as u64,
        flags as u64,
        0,
        0,
        0,
    ))
}

pub fn channel_create() -> Result<(u32, u32)> {
    let mut out = [0u32; 2];
    ret(raw(
        sys::CHANNEL_CREATE,
        out.as_mut_ptr() as u64,
        0,
        0,
        0,
        0,
        0,
    ))?;
    Ok((out[0], out[1]))
}

pub fn channel_write(h: u32, bytes: &[u8], handles: &[u32]) -> Result<u64> {
    ret(raw(
        sys::CHANNEL_WRITE,
        h as u64,
        bytes.as_ptr() as u64,
        bytes.len() as u64,
        handles.as_ptr() as u64,
        handles.len() as u64,
        0,
    ))
}

pub fn channel_read(
    h: u32,
    bytes: &mut [u8],
    handles: &mut [u32],
    actual: &mut vibe_abi::ReadResult,
) -> Result<u64> {
    ret(raw(
        sys::CHANNEL_READ,
        h as u64,
        bytes.as_mut_ptr() as u64,
        bytes.len() as u64,
        handles.as_mut_ptr() as u64,
        handles.len() as u64,
        actual as *mut _ as u64,
    ))
}

pub fn service_register(name: &str) -> Result<u32> {
    ret(raw(
        sys::SERVICE_REGISTER,
        name.as_ptr() as u64,
        name.len() as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn service_connect(name: &str) -> Result<u32> {
    ret(raw(
        sys::SERVICE_CONNECT,
        name.as_ptr() as u64,
        name.len() as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn futex_wait(addr: *const u32, expected: u32, deadline: u64) -> Result<u64> {
    ret(raw(
        sys::FUTEX_WAIT,
        addr as u64,
        expected as u64,
        deadline,
        0,
        0,
        0,
    ))
}

pub fn futex_wake(addr: *const u32, count: u32) -> Result<u64> {
    ret(raw(sys::FUTEX_WAKE, addr as u64, count as u64, 0, 0, 0, 0))
}

pub fn timer_create() -> Result<u32> {
    ret(raw(sys::TIMER_CREATE, 0, 0, 0, 0, 0, 0)).map(|v| v as u32)
}

pub fn timer_set(h: u32, deadline: u64) -> Result<u64> {
    ret(raw(sys::TIMER_SET, h as u64, deadline, 0, 0, 0, 0))
}

pub fn fs_open(path: &str, flags: u32) -> Result<u32> {
    ret(raw(
        sys::FS_OPEN,
        path.as_ptr() as u64,
        path.len() as u64,
        flags as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn file_read(h: u32, buf: &mut [u8]) -> Result<usize> {
    ret(raw(
        sys::FILE_READ,
        h as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn file_write(h: u32, buf: &[u8]) -> Result<usize> {
    ret(raw(
        sys::FILE_WRITE,
        h as u64,
        buf.as_ptr() as u64,
        buf.len() as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn file_seek(h: u32, offset: i64, whence: u32) -> Result<u64> {
    ret(raw(
        sys::FILE_SEEK,
        h as u64,
        offset as u64,
        whence as u64,
        0,
        0,
        0,
    ))
}

pub fn file_readdir(h: u32, out: &mut [vibe_abi::DirEntry]) -> Result<usize> {
    ret(raw(
        sys::FILE_READDIR,
        h as u64,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn file_get_vmo(h: u32) -> Result<u32> {
    ret(raw(sys::FILE_GET_VMO, h as u64, 0, 0, 0, 0, 0)).map(|v| v as u32)
}

pub fn sys_info(topic: u32, buf: *mut u8, len: usize) -> Result<u64> {
    ret(raw(
        sys::SYS_INFO,
        topic as u64,
        buf as u64,
        len as u64,
        0,
        0,
        0,
    ))
}

pub fn sys_poweroff(resource: u32, mode: u32) -> Result<u64> {
    ret(raw(
        sys::SYS_POWEROFF,
        resource as u64,
        mode as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn display_info(h: u32, out: &mut vibe_abi::DisplayInfo) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_INFO,
        h as u64,
        out as *mut _ as u64,
        core::mem::size_of::<vibe_abi::DisplayInfo>() as u64,
        0,
        0,
        0,
    ))
}

pub fn display_framebuffer(h: u32, cache: u32) -> Result<u32> {
    ret(raw(
        sys::DISPLAY_FRAMEBUFFER,
        h as u64,
        cache as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn display_output(h: u32, index: u32) -> Result<u32> {
    ret(raw(
        sys::DISPLAY_OUTPUT,
        h as u64,
        index as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn display_present(h: u32, rects: &[vibe_abi::DisplayRect]) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_PRESENT,
        h as u64,
        rects.as_ptr() as u64,
        rects.len() as u64,
        0,
        0,
        0,
    ))
}

/// `image` must hold `CURSOR_SIZE * CURSOR_SIZE` pixels (`INVALID` otherwise).
pub fn display_set_cursor(h: u32, image: &[u32], hot_x: u32, hot_y: u32) -> Result<u64> {
    let n = (vibe_abi::display::CURSOR_SIZE * vibe_abi::display::CURSOR_SIZE) as usize;
    if image.len() != n {
        return Err(Error::INVALID);
    }
    ret(raw(
        sys::DISPLAY_SET_CURSOR,
        h as u64,
        image.as_ptr() as u64,
        hot_x as u64,
        hot_y as u64,
        0,
        0,
    ))
}

pub fn display_move_cursor(h: u32, x: i32, y: i32) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_MOVE_CURSOR,
        h as u64,
        x as u32 as u64,
        y as u32 as u64,
        0,
        0,
        0,
    ))
}

pub fn display_hide_cursor(h: u32) -> Result<u64> {
    ret(raw(sys::DISPLAY_HIDE_CURSOR, h as u64, 0, 0, 0, 0, 0))
}

pub fn display_track_cursor(h: u32, enable: bool) -> Result<bool> {
    ret(raw(
        sys::DISPLAY_TRACK_CURSOR,
        h as u64,
        enable as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v != 0)
}

pub fn display_modes(h: u32, out: &mut [vibe_abi::DisplayMode]) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_MODES,
        h as u64,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
        0,
    ))
}

pub fn display_set_mode(h: u32, width: u32, height: u32) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_SET_MODE,
        h as u64,
        width as u64,
        height as u64,
        0,
        0,
        0,
    ))
}

pub fn input_read(h: u32, out: &mut [vibe_abi::InputEvent]) -> Result<usize> {
    ret(raw(
        sys::INPUT_READ,
        h as u64,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn input_devices(h: u32, out: &mut [vibe_abi::InputDeviceInfo]) -> Result<usize> {
    ret(raw(
        sys::INPUT_DEVICES,
        h as u64,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn input_info(h: u32, out: &mut vibe_abi::InputQueueInfo) -> Result<u64> {
    ret(raw(
        sys::INPUT_INFO,
        h as u64,
        out as *mut _ as u64,
        core::mem::size_of::<vibe_abi::InputQueueInfo>() as u64,
        0,
        0,
        0,
    ))
}

// ---- network -------------------------------------------------------------------------------

pub fn socket_create(family: u16, kind: u32) -> Result<u32> {
    ret(raw(
        sys::SOCKET_CREATE,
        family as u64,
        kind as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn socket_bind(h: u32, addr: &vibe_abi::SockAddr) -> Result<u64> {
    ret(raw(
        sys::SOCKET_BIND,
        h as u64,
        addr as *const _ as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn socket_connect(h: u32, addr: &vibe_abi::SockAddr, deadline: u64) -> Result<u64> {
    ret(raw(
        sys::SOCKET_CONNECT,
        h as u64,
        addr as *const _ as u64,
        deadline,
        0,
        0,
        0,
    ))
}

pub fn socket_listen(h: u32, backlog: u32) -> Result<u64> {
    ret(raw(
        sys::SOCKET_LISTEN,
        h as u64,
        backlog as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn socket_accept(h: u32, peer: &mut vibe_abi::SockAddr, deadline: u64) -> Result<u32> {
    ret(raw(
        sys::SOCKET_ACCEPT,
        h as u64,
        peer as *mut _ as u64,
        deadline,
        0,
        0,
        0,
    ))
    .map(|v| v as u32)
}

pub fn socket_send(h: u32, buf: &[u8], deadline: u64) -> Result<usize> {
    ret(raw(
        sys::SOCKET_SEND,
        h as u64,
        buf.as_ptr() as u64,
        buf.len() as u64,
        0,
        deadline,
        0,
    ))
    .map(|v| v as usize)
}

pub fn socket_recv(h: u32, buf: &mut [u8], deadline: u64) -> Result<usize> {
    ret(raw(
        sys::SOCKET_RECV,
        h as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        deadline,
        0,
    ))
    .map(|v| v as usize)
}

pub fn socket_sendto(h: u32, buf: &[u8], to: &vibe_abi::SockAddr, deadline: u64) -> Result<usize> {
    ret(raw(
        sys::SOCKET_SENDTO,
        h as u64,
        buf.as_ptr() as u64,
        buf.len() as u64,
        to as *const _ as u64,
        0,
        deadline,
    ))
    .map(|v| v as usize)
}

pub fn socket_recvfrom(
    h: u32,
    buf: &mut [u8],
    info: &mut vibe_abi::DatagramInfo,
    deadline: u64,
) -> Result<usize> {
    ret(raw(
        sys::SOCKET_RECVFROM,
        h as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        info as *mut _ as u64,
        0,
        deadline,
    ))
    .map(|v| v as usize)
}

pub fn socket_shutdown(h: u32, how: u32) -> Result<u64> {
    ret(raw(sys::SOCKET_SHUTDOWN, h as u64, how as u64, 0, 0, 0, 0))
}

pub fn socket_info(h: u32, out: &mut vibe_abi::SocketInfo) -> Result<u64> {
    ret(raw(
        sys::SOCKET_INFO,
        h as u64,
        out as *mut _ as u64,
        core::mem::size_of::<vibe_abi::SocketInfo>() as u64,
        0,
        0,
        0,
    ))
}

pub fn net_info(out: &mut vibe_abi::NetInfo) -> Result<u64> {
    net_info_watched(out, 0)
}

/// `NET_INFO` clearing net watch `watch` (0: none) first.
pub fn net_info_watched(out: &mut vibe_abi::NetInfo, watch: u32) -> Result<u64> {
    ret(raw(
        sys::NET_INFO,
        out as *mut _ as u64,
        core::mem::size_of::<vibe_abi::NetInfo>() as u64,
        watch as u64,
        0,
        0,
        0,
    ))
}

pub fn net_sockets(out: &mut [vibe_abi::NetSocket]) -> Result<usize> {
    ret(raw(
        sys::NET_SOCKETS,
        out.as_mut_ptr() as u64,
        out.len() as u64,
        0,
        0,
        0,
        0,
    ))
    .map(|v| v as usize)
}

pub fn net_watch() -> Result<u32> {
    ret(raw(sys::NET_WATCH, 0, 0, 0, 0, 0, 0)).map(|v| v as u32)
}

/// `WIFI` (see `vibe_abi::sys::WIFI`).
pub fn bt(resource: u32, op: u32, arg: u64, len: usize) -> Result<u64> {
    ret(raw(
        sys::BT,
        resource as u64,
        op as u64,
        arg,
        len as u64,
        0,
        0,
    ))
}

pub fn vc_open(resource: u32, fourcc: u32, version: u16, version_min: u16) -> Result<u64> {
    ret(raw(
        sys::VC_OPEN,
        resource as u64,
        fourcc as u64,
        version as u64 | (version_min as u64) << 16,
        0,
        0,
        0,
    ))
}

pub fn vc_send(h: u32, data: &[u8]) -> Result<u64> {
    ret(raw(
        sys::VC_SEND,
        h as u64,
        data.as_ptr() as u64,
        data.len() as u64,
        0,
        0,
        0,
    ))
}

pub fn vc_recv(h: u32, buf: &mut [u8]) -> Result<u64> {
    ret(raw(
        sys::VC_RECV,
        h as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
        0,
    ))
}

pub fn vc_bulk(h: u32, dir: u64, vmo: u32, offset: u64, len: u64) -> Result<u64> {
    ret(raw(sys::VC_BULK, h as u64, dir, vmo as u64, offset, len, 0))
}

pub fn vc_buffer(resource: u32, size: usize, vc_handle: &mut u32) -> Result<u64> {
    ret(raw(
        sys::VC_BUFFER,
        resource as u64,
        size as u64,
        vc_handle as *mut u32 as u64,
        0,
        0,
        0,
    ))
}

pub fn display_video(h: u32, planes: &[vibe_abi::VideoPlane]) -> Result<u64> {
    ret(raw(
        sys::DISPLAY_VIDEO,
        h as u64,
        planes.as_ptr() as u64,
        planes.len() as u64,
        0,
        0,
        0,
    ))
}

pub fn wifi(resource: u32, op: u32, buf: *mut u8, len: usize) -> Result<u64> {
    ret(raw(
        sys::WIFI,
        resource as u64,
        op as u64,
        buf as u64,
        len as u64,
        0,
        0,
    ))
}

pub fn net_configure(resource: u32, cfg: &vibe_abi::NetConfig) -> Result<u64> {
    ret(raw(
        sys::NET_CONFIGURE,
        resource as u64,
        cfg as *const _ as u64,
        core::mem::size_of::<vibe_abi::NetConfig>() as u64,
        0,
        0,
        0,
    ))
}

/// Nanoseconds since the Unix epoch (UTC); `UNSUPPORTED` without an RTC.
pub fn clock_wall() -> Result<u64> {
    ret(raw(sys::CLOCK_WALL, 0, 0, 0, 0, 0, 0))
}

/// Returns the step taken (ns; negative: the clock went back).
pub fn clock_set(resource: u32, unix_ns: u64) -> Result<i64> {
    let mut step = 0i64;
    ret(raw(
        sys::CLOCK_SET,
        resource as u64,
        unix_ns,
        &mut step as *mut i64 as u64,
        0,
        0,
        0,
    ))?;
    Ok(step)
}

#[cold]
fn unreachable_exit() -> ! {
    // The kernel never returns from an exit; if it somehow did, stop here.
    // SAFETY: an undefined instruction kills the process.
    unsafe { asm!("udf #0", options(noreturn)) }
}

pub fn random(buf: &mut [u8]) -> Result<u64> {
    ret(raw(
        sys::RANDOM,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn secret_read(resource: u32, name: &[u8], buf: &mut [u8]) -> Result<u64> {
    ret(raw(
        sys::SECRET_READ,
        resource as u64,
        name.as_ptr() as u64,
        name.len() as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
    ))
}

pub fn secret_write(resource: u32, name: &[u8], data: &[u8]) -> Result<u64> {
    ret(raw(
        sys::SECRET_WRITE,
        resource as u64,
        name.as_ptr() as u64,
        name.len() as u64,
        data.as_ptr() as u64,
        data.len() as u64,
        0,
    ))
}

pub fn secret_remove(resource: u32, name: &[u8]) -> Result<u64> {
    ret(raw(
        sys::SECRET_REMOVE,
        resource as u64,
        name.as_ptr() as u64,
        name.len() as u64,
        0,
        0,
        0,
    ))
}

// ---- GPIO --------------------------------------------------------------------------------------

pub fn gpio_open(pin: u32) -> Result<u64> {
    ret(raw(sys::GPIO_OPEN, pin as u64, 0, 0, 0, 0, 0))
}

pub fn gpio_config(h: u32, mode: u64, pull: u64) -> Result<u64> {
    ret(raw(sys::GPIO_CONFIG, h as u64, mode, pull, 0, 0, 0))
}

pub fn gpio_read(h: u32) -> Result<u64> {
    ret(raw(sys::GPIO_READ, h as u64, 0, 0, 0, 0, 0))
}

pub fn gpio_write(h: u32, level: u64) -> Result<u64> {
    ret(raw(sys::GPIO_WRITE, h as u64, level, 0, 0, 0, 0))
}

pub fn gpio_watch(h: u32, edges: u64) -> Result<u64> {
    ret(raw(sys::GPIO_WATCH, h as u64, edges, 0, 0, 0, 0))
}

pub fn gpio_events(h: u32, out: &mut vibe_abi::gpio::GpioEvents) -> Result<u64> {
    ret(raw(sys::GPIO_EVENTS, h as u64, out as *mut _ as u64, 0, 0, 0, 0))
}

pub fn gpio_info(pin: u32) -> Result<u64> {
    ret(raw(sys::GPIO_INFO, pin as u64, 0, 0, 0, 0, 0))
}

// ---- I2C, SPI, PWM --------------------------------------------------------------------------------

pub fn i2c_open(bus: u32) -> Result<u64> {
    ret(raw(sys::I2C_OPEN, bus as u64, 0, 0, 0, 0, 0))
}

pub fn i2c_config(h: u32, hz: u32) -> Result<u64> {
    ret(raw(sys::I2C_CONFIG, h as u64, hz as u64, 0, 0, 0, 0))
}

pub fn i2c_transfer(h: u32, addr: u8, write: &[u8], read: &mut [u8]) -> Result<u64> {
    let w = if write.is_empty() { 0 } else { write.as_ptr() as u64 };
    let r = if read.is_empty() { 0 } else { read.as_mut_ptr() as u64 };
    ret(raw(sys::I2C_TRANSFER, h as u64, addr as u64, w, write.len() as u64, r, read.len() as u64))
}

pub fn spi_open(bus: u32) -> Result<u64> {
    ret(raw(sys::SPI_OPEN, bus as u64, 0, 0, 0, 0, 0))
}

pub fn spi_config(h: u32, hz: u32, mode: u64) -> Result<u64> {
    ret(raw(sys::SPI_CONFIG, h as u64, hz as u64, mode, 0, 0, 0))
}

/// `tx`/`rx`: `None` sends zeros / discards what comes back.
pub fn spi_transfer(h: u32, cs: u8, tx: Option<&[u8]>, rx: Option<&mut [u8]>, len: usize) -> Result<u64> {
    let t = tx.map_or(0, |t| t.as_ptr() as u64);
    let r = rx.map_or(0, |r| r.as_mut_ptr() as u64);
    ret(raw(sys::SPI_TRANSFER, h as u64, cs as u64, t, r, len as u64, 0))
}

pub fn pwm_open(ch: u32) -> Result<u64> {
    ret(raw(sys::PWM_OPEN, ch as u64, 0, 0, 0, 0, 0))
}

pub fn pwm_set(h: u32, period_ns: u64, duty_ns: u64) -> Result<u64> {
    ret(raw(sys::PWM_SET, h as u64, period_ns, duty_ns, 0, 0, 0))
}

// ---- UART -----------------------------------------------------------------------------------------

pub fn led(which: u32, mode: u32) -> Result<u64> {
    ret(raw(sys::LED, which as u64, mode as u64, 0, 0, 0, 0))
}

pub fn hevc_open(resource: u32) -> Result<u64> {
    ret(raw(sys::HEVC_OPEN, resource as u64, 0, 0, 0, 0, 0))
}

pub fn hevc_decode(h: u32, job: &vibe_abi::hevc::Job) -> Result<u64> {
    ret(raw(
        sys::HEVC_DECODE,
        h as u64,
        job as *const vibe_abi::hevc::Job as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn bt_audio_open(resource: u32) -> Result<u64> {
    ret(raw(sys::BT_AUDIO_OPEN, resource as u64, 0, 0, 0, 0, 0))
}

pub fn bt_audio_info(h: u32, out: &mut vibe_abi::BtAudioInfo) -> Result<u64> {
    ret(raw(
        sys::BT_AUDIO_INFO,
        h as u64,
        out as *mut vibe_abi::BtAudioInfo as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn bt_audio_write(h: u32, generation: u32, frames: &[u8]) -> Result<u64> {
    ret(raw(
        sys::BT_AUDIO_WRITE,
        h as u64,
        generation as u64,
        frames.as_ptr() as u64,
        frames.len() as u64,
        0,
        0,
    ))
}

pub fn bt_audio_control(h: u32, op: u32) -> Result<u64> {
    ret(raw(sys::BT_AUDIO_CONTROL, h as u64, op as u64, 0, 0, 0, 0))
}

pub fn bt_mic_open(resource: u32) -> Result<u64> {
    ret(raw(sys::BT_MIC_OPEN, resource as u64, 0, 0, 0, 0, 0))
}

pub fn bt_mic_info(h: u32, out: &mut vibe_abi::BtMicInfo) -> Result<u64> {
    ret(raw(
        sys::BT_MIC_INFO,
        h as u64,
        out as *mut vibe_abi::BtMicInfo as u64,
        0,
        0,
        0,
        0,
    ))
}

pub fn bt_mic_read(h: u32, generation: u32, buf: &mut [u8]) -> Result<u64> {
    ret(raw(
        sys::BT_MIC_READ,
        h as u64,
        generation as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    ))
}

pub fn uart_open(port: u32, flags: u64) -> Result<u64> {
    ret(raw(sys::UART_OPEN, port as u64, flags, 0, 0, 0, 0))
}

pub fn uart_config(h: u32, baud: u32) -> Result<u64> {
    ret(raw(sys::UART_CONFIG, h as u64, baud as u64, 0, 0, 0, 0))
}

pub fn uart_read(h: u32, buf: &mut [u8]) -> Result<u64> {
    ret(raw(sys::UART_READ, h as u64, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0, 0))
}

pub fn uart_write(h: u32, buf: &[u8]) -> Result<u64> {
    ret(raw(sys::UART_WRITE, h as u64, buf.as_ptr() as u64, buf.len() as u64, 0, 0, 0))
}

pub fn uart_pending(h: u32) -> Result<u64> {
    ret(raw(sys::UART_PENDING, h as u64, 0, 0, 0, 0, 0))
}

// ---- hardware video decoder --------------------------------------------------------------------

pub fn vdec_open(resource: u32, codec: u64) -> Result<u64> {
    ret(raw(sys::VDEC_OPEN, resource as u64, codec, 0, 0, 0, 0))
}

pub fn vdec_feed(h: u32, data: &[u8], timestamp: u64) -> Result<u64> {
    ret(raw(
        sys::VDEC_FEED,
        h as u64,
        data.as_ptr() as u64,
        data.len() as u64,
        timestamp,
        0,
        0,
    ))
}

pub fn vdec_next(h: u32, out: &mut vibe_abi::VdecEvent) -> Result<u64> {
    ret(raw(
        sys::VDEC_NEXT,
        h as u64,
        out as *mut _ as u64,
        core::mem::size_of::<vibe_abi::VdecEvent>() as u64,
        0,
        0,
        0,
    ))
}

pub fn vdec_release(h: u32, index: u32, ticket: u32) -> Result<u64> {
    ret(raw(
        sys::VDEC_RELEASE,
        h as u64,
        index as u64,
        ticket as u64,
        0,
        0,
        0,
    ))
}

pub fn vdec_buffer(h: u32, set: u32, index: u32, out: &mut vibe_abi::VdecBuffer) -> Result<u64> {
    ret(raw(
        sys::VDEC_BUFFER,
        h as u64,
        set as u64,
        index as u64,
        out as *mut _ as u64,
        0,
        0,
    ))
}

pub fn vdec_control(h: u32, op: u64) -> Result<u64> {
    ret(raw(sys::VDEC_CONTROL, h as u64, op, 0, 0, 0, 0))
}
