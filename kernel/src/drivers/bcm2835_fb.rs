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
const TAG_GET_OVERSCAN: u32 = 0x0004_000a;
const TAG_SET_OVERSCAN: u32 = 0x0004_800a;
const TAG_GET_EDID_BLOCK: u32 = 0x0003_0020;
/// A given display's EDID block (block, display number, then the bytes).
const TAG_GET_EDID_BLOCK_DISPLAY: u32 = 0x0003_0023;
/// How many displays the firmware drives, and which one the framebuffer tags that follow
/// apply to (it stays chosen for later messages too: put back to 0 after use).
const TAG_GET_NUM_DISPLAYS: u32 = 0x0004_0013;
const TAG_SET_DISPLAY_NUM: u32 = 0x0004_8013;
/// Pixel order 0: blue in the lowest byte (the firmware calls it "BGR").
const PIXEL_ORDER_BGR: u32 = 0;
const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const MAX_SIDE: u32 = 4096;

/// Registers the display: the HVS driver ([`super::bcm2835_hvs`]) at the screen's size, else a
/// framebuffer from the firmware shown plainly. Returns whether one is registered.
pub fn probe() -> bool {
    if !mbox::available() {
        return false;
    }
    let (w, h) = size();
    // The display hardware driven directly, from RAM: no framebuffer in the GPU's memory (which
    // the video decoder needs).
    let mode = ModeInfo {
        width: w,
        height: h,
        stride: w * 4,
        format: PixelFormat::Xrgb8888,
    };
    if super::bcm2835_hvs::register(mode) {
        // The Pi 4's second HDMI port, when a monitor is on it.
        super::bcm2835_hvs::register_second();
        return true;
    }
    match allocate(w, h) {
        Ok((base, _, mode)) => super::lfb::register_firmware_fb(base, mode),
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
    log_edid();
    // The firmware's size is the HDMI mode less its overscan border (48 px a side by default):
    // ask for the whole mode, with no overscan (see `allocate`).
    let mut msg = [0u32; 24];
    let firmware = mbox::build(
        &mut msg,
        &[
            (TAG_GET_PHYSICAL_SIZE, &[0, 0]),
            (TAG_GET_OVERSCAN, &[0; 4]),
        ],
    )
    .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
    .ok()
    .and_then(|n| {
        let (w, h) = mbox::find(&msg[..n], TAG_GET_PHYSICAL_SIZE).map(|v| (v[0], v[1]))?;
        let (t, b, l, r) = mbox::find(&msg[..n], TAG_GET_OVERSCAN)
            .filter(|v| v.len() >= 4 && v.iter().all(|&x| x <= 512))
            .map_or((0, 0, 0, 0), |v| (v[0], v[1], v[2], v[3]));
        if t + b + l + r > 0 {
            info!(
                "bcm2835-fb: firmware area {}x{} + overscan {}/{}/{}/{} (top/bottom/left/right)",
                w, h, t, b, l, r
            );
        }
        Some((w + l + r, h + t + b))
    });
    match firmware {
        Some((w, h)) if sane(w, h) => (w, h),
        _ => DEFAULT_SIZE,
    }
}

/// Logs what the connected display says about itself (EDID block 0, read by the firmware):
/// its name and preferred mode. Nothing depends on it: the firmware picks the HDMI mode.
fn log_edid() {
    let Some(edid) = edid_block(0) else {
        return; // no display, or a firmware (QEMU) without EDID
    };
    if edid[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] {
        return;
    }
    let mut name = alloc::string::String::new();
    let mut preferred = None;
    for d in edid[54..126].as_chunks::<18>().0 {
        let clock = u16::from_le_bytes([d[0], d[1]]) as u32;
        if clock != 0 && preferred.is_none() {
            let w = d[2] as u32 | ((d[4] as u32 & 0xf0) << 4);
            let h = d[5] as u32 | ((d[7] as u32 & 0xf0) << 4);
            preferred = Some((w, h, clock / 100));
        } else if clock == 0 && d[3] == 0xfc {
            name = d[5..18]
                .iter()
                .take_while(|&&c| c != b'\n')
                .map(|&c| {
                    if c.is_ascii_graphic() || c == b' ' {
                        c as char
                    } else {
                        '?'
                    }
                })
                .collect::<alloc::string::String>()
                .trim()
                .into();
        }
    }
    if !name.is_empty() {
        crate::hwinfo::set("display.monitor", &name);
    }
    if let Some((w, h, _)) = preferred {
        crate::hwinfo::set("display.preferred_mode", &alloc::format!("{w}x{h}"));
    }
    match preferred {
        Some((w, h, mhz)) => info!(
            "hdmi: display \"{}\", preferred mode {}x{} ({} MHz pixel clock)",
            name, w, h, mhz
        ),
        None => info!("hdmi: display \"{}\"", name),
    }
}

/// EDID block `n` of the connected display, as the firmware read it.
fn edid_block(n: u32) -> Option<[u8; 128]> {
    let mut msg = [0u32; 48];
    let mut req = [0u32; 34]; // block number, status, 128 bytes
    req[0] = n;
    let v = mbox::build(&mut msg, &[(TAG_GET_EDID_BLOCK, &req)])
        .and_then(|k| mbox::property(&mut msg[..k]).map(|_| k))
        .ok()
        .and_then(|k| mbox::find(&msg[..k], TAG_GET_EDID_BLOCK).map(|v| v.to_vec()))?;
    if v.len() < 34 || v[1] != 0 {
        return None;
    }
    let mut b = [0u8; 128];
    for (i, w) in v[2..34].iter().enumerate() {
        b[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    Some(b)
}

/// Block `n` of display `display`'s EDID (the Pi 4's second HDMI port is display 1).
fn edid_block_of(display: u32, n: u32) -> Option<[u8; 128]> {
    if display == 0 {
        return edid_block(n);
    }
    let mut msg = [0u32; 48];
    let mut req = [0u32; 34]; // block number, display, 128 bytes
    req[0] = n;
    req[1] = display;
    let v = mbox::build(&mut msg, &[(TAG_GET_EDID_BLOCK_DISPLAY, &req)])
        .and_then(|k| mbox::property(&mut msg[..k]).map(|_| k))
        .ok()
        .and_then(|k| {
            mbox::find(&msg[..k], TAG_GET_EDID_BLOCK_DISPLAY).map(|v| v.to_vec())
        })?;
    if v.len() < 34 || v[0] != n {
        return None;
    }
    let mut b = [0u8; 128];
    for (i, w) in v[2..34].iter().enumerate() {
        b[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    // A display that is not there reads as zeros.
    (b[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]).then_some(b)
}

/// The display's EDID: the base block and its extensions (up to 3).
pub(super) fn edid_blocks() -> alloc::vec::Vec<[u8; 128]> {
    edid_blocks_of(0)
}

/// Display `display`'s EDID: the base block and its extensions (up to 3).
pub(super) fn edid_blocks_of(display: u32) -> alloc::vec::Vec<[u8; 128]> {
    let mut v = alloc::vec::Vec::new();
    let Some(b0) = edid_block_of(display, 0) else {
        return v;
    };
    let ext = (b0[126] as u32).min(3);
    v.push(b0);
    for n in 1..=ext {
        match edid_block_of(display, n) {
            Some(b) => v.push(b),
            None => break,
        }
    }
    v
}

/// How many displays the firmware drives (1 if it cannot say).
pub(super) fn display_count() -> u32 {
    let mut msg = [0u32; 16];
    mbox::build(&mut msg, &[(TAG_GET_NUM_DISPLAYS, &[0])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_GET_NUM_DISPLAYS).and_then(|v| v.first().copied()))
        .filter(|&n| (1..=8).contains(&n))
        .unwrap_or(1)
}

/// Display `display`'s size: its HDMI mode, overscan included (as [`size`] for display 0).
pub(super) fn display_size(display: u32) -> Option<(u32, u32)> {
    let mut msg = [0u32; 32];
    let n = mbox::build(
        &mut msg,
        &[
            (TAG_SET_DISPLAY_NUM, &[display]),
            (TAG_GET_PHYSICAL_SIZE, &[0, 0]),
            (TAG_GET_OVERSCAN, &[0; 4]),
            (TAG_SET_DISPLAY_NUM, &[0]),
        ],
    )
    .ok()?;
    mbox::property(&mut msg[..n]).ok()?;
    let (w, h) = mbox::find(&msg[..n], TAG_GET_PHYSICAL_SIZE).map(|v| (v[0], v[1]))?;
    let (t, b, l, r) = mbox::find(&msg[..n], TAG_GET_OVERSCAN)
        .filter(|v| v.len() >= 4 && v.iter().all(|&x| x <= 512))
        .map_or((0, 0, 0, 0), |v| (v[0], v[1], v[2], v[3]));
    let (w, h) = (w + l + r, h + t + b);
    ((16..=MAX_SIDE).contains(&w) && (16..=MAX_SIDE).contains(&h)).then_some((w, h))
}

/// Has the firmware turn display `display` on at `w x h`: a framebuffer of that size from it
/// (in GPU memory, kept: the display goes dark without one), which the HVS driver then takes
/// the channel of. Display 0 is chosen again afterwards.
pub(super) fn wake_display(display: u32, w: u32, h: u32) -> bool {
    let chosen = |d: u32| {
        let mut msg = [0u32; 16];
        mbox::build(&mut msg, &[(TAG_SET_DISPLAY_NUM, &[d])])
            .and_then(|n| mbox::property(&mut msg[..n]))
            .is_ok()
    };
    if !chosen(display) {
        return false;
    }
    let ok = allocate(w, h).is_ok();
    chosen(0);
    ok
}

/// The highest pixel clock the firmware drives the HDMI link at (`hdmi_pixel_freq_limit`; the
/// Pi 3's default is 162 MHz), in kHz.
pub(super) fn max_pixel_clock_khz() -> u32 {
    const TAG_GET_DISPLAY_CFG: u32 = 0x0004_0018;
    const PI3_DEFAULT_KHZ: u32 = 162_000;
    let mut msg = [0u32; 16];
    mbox::build(&mut msg, &[(TAG_GET_DISPLAY_CFG, &[0; 4])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_GET_DISPLAY_CFG).and_then(|v| v.first().copied()))
        .filter(|&hz| hz >= 25_000_000)
        .map_or(PI3_DEFAULT_KHZ, |hz| hz / 1000)
}

/// Asks the firmware to drive the HDMI output with timing `t` (the tag Linux's firmware-KMS
/// driver uses). The firmware answers without a status: [`super::bcm2835_hvs`] checks the
/// result on the display hardware.
pub(super) fn set_timing(t: &super::edid::Timing, display: u32) -> Result<(), MboxError> {
    const TAG_GET_DISPLAY_ID: u32 = 0x0004_0016;
    const TAG_SET_TIMING: u32 = 0x0004_8017;
    // The firmware's id of the display (2: HDMI 0, 7: HDMI 1 on the Pi 4).
    let mut msg = [0u32; 24];
    let id = mbox::build(&mut msg, &[(TAG_GET_DISPLAY_ID, &[display, 0])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_GET_DISPLAY_ID).and_then(|v| v.first().copied()))
        .unwrap_or(if display == 0 { 2 } else { 7 });
    let (w, h) = (t.width as u32, t.height as u32);
    let hs = w + t.hfp as u32;
    let he = hs + t.hsync as u32;
    let vs = h + t.vfp as u32;
    let ve = vs + t.vsync as u32;
    let flags = t.hsync_pos as u32 | (t.vsync_pos as u32) << 1;
    // display (u8), padding (u8), CEA code (u16); clock (kHz); hdisplay, hsync_start;
    // hsync_end, htotal; hskew, vdisplay; vsync_start, vsync_end; vtotal, vscan; vrefresh,
    // padding; flags.
    let words = [
        (id & 0xff) | (t.vic as u32) << 16,
        t.clock_khz,
        w | hs << 16,
        he | t.htotal() << 16,
        h << 16,
        vs | ve << 16,
        t.vtotal(),
        ((t.refresh_mhz() + 500) / 1000).clamp(1, 0xffff),
        flags,
    ];
    let mut msg = [0u32; 24];
    let n = mbox::build(&mut msg, &[(TAG_SET_TIMING, &words)])?;
    mbox::property(&mut msg[..n])
}

/// A `w x h` framebuffer from the firmware: its CPU and bus address, and the mode.
fn allocate(w: u32, h: u32) -> Result<(u64, u32, ModeInfo), MboxError> {
    let virt_h = h;
    let mut msg = [0u32; 48];
    let n = mbox::build(
        &mut msg,
        &[
            (TAG_SET_PHYSICAL_SIZE, &[w, h]),
            (TAG_SET_VIRTUAL_SIZE, &[w, virt_h]),
            (TAG_SET_VIRTUAL_OFFSET, &[0, 0]),
            (TAG_SET_DEPTH, &[32]),
            (TAG_SET_PIXEL_ORDER, &[PIXEL_ORDER_BGR]),
            // The whole mode is ours: no border.
            (TAG_SET_OVERSCAN, &[0, 0, 0, 0]),
            // In: alignment; out: bus address and size.
            (TAG_ALLOCATE_BUFFER, &[crate::mm::PAGE_SIZE as u32, 0]),
            (TAG_GET_PITCH, &[0]),
        ],
    )?;
    let msg = &mut msg[..n];
    mbox::property(msg)?;
    let get = |tag| mbox::find(msg, tag).ok_or(MboxError::Firmware(tag));
    let phys = get(TAG_SET_PHYSICAL_SIZE)?;
    let virt = get(TAG_SET_VIRTUAL_SIZE)?;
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
    if virt.get(1).copied() != Some(virt_h) {
        warn!(
            "bcm2835-fb: asked for a virtual height of {}, the firmware gave {:?}",
            virt_h,
            virt.get(1)
        );
        return Err(MboxError::Firmware(TAG_SET_VIRTUAL_SIZE));
    }
    if bus == 0 || (size as u64) < pitch as u64 * virt_h as u64 || pitch < width * 4 {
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
        bus,
        ModeInfo {
            width,
            height,
            stride: pitch,
            format: PixelFormat::Xrgb8888,
        },
    ))
}
