//! Raspberry Pi framebuffer from the VideoCore firmware, asked for through the mailbox property
//! channel ([`super::bcm2835_mbox`]): 32 bits per pixel in the system's own format (little-endian
//! B, G, R, A bytes = `0xAARRGGBB`), at `res=WxH` or the size of the connected display.
//!
//! The firmware allocates the buffer in GPU memory (outside the ARM's RAM), so it is mapped
//! write-combining and nothing needs cleaning on present ([`super::lfb`]). The mode is fixed once
//! allocated: changing it means asking for a new buffer, which this driver does not do yet.

use super::bcm2835_mbox::{self as mbox, MboxError};
use super::display::{ModeInfo, PixelFormat};
use crate::{bootargs, info, warn};

const TAG_GET_PHYSICAL_SIZE: u32 = 0x0004_0003;
const TAG_SET_PHYSICAL_SIZE: u32 = 0x0004_8003;
const TAG_SET_VIRTUAL_SIZE: u32 = 0x0004_8004;
const TAG_SET_VIRTUAL_OFFSET: u32 = 0x0004_8009;
const TAG_SET_DEPTH: u32 = 0x0004_8005;
const TAG_SET_PIXEL_ORDER: u32 = 0x0004_8006;
const TAG_ALLOCATE_BUFFER: u32 = 0x0004_0001;
const TAG_GET_PITCH: u32 = 0x0004_0008;
/// Pixel order 0: blue in the lowest byte (the firmware calls it "BGR").
const PIXEL_ORDER_BGR: u32 = 0;
const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const MAX_SIDE: u32 = 4096;

/// Asks the firmware for a framebuffer and registers it as the display. Returns whether it did.
pub fn probe() -> bool {
    if !mbox::available() {
        return false;
    }
    let (w, h) = size();
    match allocate(w, h) {
        Ok((base, mode)) => super::lfb::register_firmware_fb(base, mode),
        Err(e) => {
            warn!(
                "bcm2835-fb: no {}x{} framebuffer from the firmware: {:?}",
                w, h, e
            );
            false
        }
    }
}

/// `res=WxH`, else the connected display's size, else [`DEFAULT_SIZE`].
fn size() -> (u32, u32) {
    let sane = |w: u32, h: u32| (16..=MAX_SIDE).contains(&w) && (16..=MAX_SIDE).contains(&h);
    if let Some((w, h)) = bootargs::value("res")
        .and_then(|v| v.split_once(['x', 'X']))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .filter(|&(w, h)| sane(w, h))
    {
        return (w, h);
    }
    let mut msg = [0u32; 16];
    let firmware = mbox::build(&mut msg, &[(TAG_GET_PHYSICAL_SIZE, &[0, 0])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_GET_PHYSICAL_SIZE).map(|v| (v[0], v[1])));
    match firmware {
        Some((w, h)) if sane(w, h) => (w, h),
        _ => DEFAULT_SIZE,
    }
}

fn allocate(w: u32, h: u32) -> Result<(u64, ModeInfo), MboxError> {
    let mut msg = [0u32; 48];
    let n = mbox::build(
        &mut msg,
        &[
            (TAG_SET_PHYSICAL_SIZE, &[w, h]),
            (TAG_SET_VIRTUAL_SIZE, &[w, h]),
            (TAG_SET_VIRTUAL_OFFSET, &[0, 0]),
            (TAG_SET_DEPTH, &[32]),
            (TAG_SET_PIXEL_ORDER, &[PIXEL_ORDER_BGR]),
            // In: alignment; out: bus address and size.
            (TAG_ALLOCATE_BUFFER, &[crate::mm::PAGE_SIZE as u32, 0]),
            (TAG_GET_PITCH, &[0]),
        ],
    )?;
    let msg = &mut msg[..n];
    mbox::property(msg)?;
    let get = |tag| mbox::find(msg, tag).ok_or(MboxError::Firmware(tag));
    let phys = get(TAG_SET_PHYSICAL_SIZE)?;
    let depth = get(TAG_SET_DEPTH)?[0];
    let order = get(TAG_SET_PIXEL_ORDER)?[0];
    let alloc = get(TAG_ALLOCATE_BUFFER)?;
    let pitch = get(TAG_GET_PITCH)?[0];
    let (width, height, bus, size) = (phys[0], phys[1], alloc[0], alloc[1]);
    if depth != 32 || order != PIXEL_ORDER_BGR {
        warn!(
            "bcm2835-fb: firmware gave depth {} pixel order {}",
            depth, order
        );
        return Err(MboxError::Firmware(TAG_SET_DEPTH));
    }
    if bus == 0 || (size as u64) < pitch as u64 * height as u64 || pitch < width * 4 {
        warn!(
            "bcm2835-fb: bad buffer: bus {:#x} size {} pitch {} for {}x{}",
            bus, size, pitch, width, height
        );
        return Err(MboxError::Firmware(TAG_ALLOCATE_BUFFER));
    }
    let base = mbox::cpu_address(bus);
    info!(
        "bcm2835-fb: display {}x{} (pitch {}) at {:#x} (bus {:#x}, {} KiB)",
        width,
        height,
        pitch,
        base,
        bus,
        size / 1024
    );
    Ok((
        base,
        ModeInfo {
            width,
            height,
            stride: pitch,
            format: PixelFormat::Xrgb8888,
        },
    ))
}
