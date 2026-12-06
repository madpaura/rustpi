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
/// Pixel order 0: blue in the lowest byte (the firmware calls it "BGR").
const PIXEL_ORDER_BGR: u32 = 0;
const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const MAX_SIDE: u32 = 4096;

/// Asks the firmware for a framebuffer and registers it as the display. Returns whether it did.
///
/// Two screens' worth of height first, for the HVS driver's page flips
/// ([`super::bcm2835_hvs`]); a firmware short of GPU memory gets asked for one, shown as a plain
/// framebuffer.
pub fn probe() -> bool {
    if !mbox::available() {
        return false;
    }
    let (w, h) = size();
    if bootargs::value("hvs") != Some("off") {
        match allocate(w, h, 2) {
            Ok((base, bus, mode)) => {
                return super::bcm2835_hvs::register(base, bus, mode)
                    || super::lfb::register_firmware_fb(base, mode);
            }
            Err(e) => warn!(
                "bcm2835-fb: no double-height {}x{} framebuffer ({:?}): one buffer",
                w, h, e
            ),
        }
    }
    match allocate(w, h, 1) {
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

/// The display's EDID: the base block and its extensions (up to 3).
pub(super) fn edid_blocks() -> alloc::vec::Vec<[u8; 128]> {
    let mut v = alloc::vec::Vec::new();
    let Some(b0) = edid_block(0) else { return v };
    let ext = (b0[126] as u32).min(3);
    v.push(b0);
    for n in 1..=ext {
        match edid_block(n) {
            Some(b) => v.push(b),
            None => break,
        }
    }
    v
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
pub(super) fn set_timing(t: &super::edid::Timing) -> Result<(), MboxError> {
    const TAG_GET_DISPLAY_ID: u32 = 0x0004_0016;
    const TAG_SET_TIMING: u32 = 0x0004_8017;
    // The firmware's id of display 0 (2: HDMI 0 on the Pi 3).
    let mut msg = [0u32; 24];
    let id = mbox::build(&mut msg, &[(TAG_GET_DISPLAY_ID, &[0, 0])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_GET_DISPLAY_ID).and_then(|v| v.first().copied()))
        .unwrap_or(2);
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

/// Gives the framebuffer back to the firmware (before asking for one of another size).
pub(super) fn release_buffer() {
    const TAG_RELEASE_BUFFER: u32 = 0x0004_8001;
    let mut msg = [0u32; 8];
    if let Ok(n) = mbox::build(&mut msg, &[(TAG_RELEASE_BUFFER, &[])]) {
        let _ = mbox::property(&mut msg[..n]);
    }
}

/// The first row of the second screen of a two-screen framebuffer: the first row after the first
/// screen that starts on a page boundary (each screen is mapped on its own, whole pages: with
/// 1440 x 900, say, the first screen ends mid-page).
fn second_row(height: u32, stride: u32) -> u32 {
    let page = crate::mm::PAGE_SIZE as u32;
    let mut a = stride;
    let mut b = page;
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let step = page / a.max(1);
    height.div_ceil(step) * step
}

crate::ktest!(
    fn bcm2835_fb_second_screen_is_page_aligned() {
        // Whole pages already: right after the first screen.
        assert_eq!(second_row(1080, 7680), 1080);
        assert_eq!(second_row(720, 5120), 720);
        // 1440 x 900 ends mid-page: 32-row steps (5760 = 45 * 128).
        assert_eq!(second_row(900, 5760), 928);
        for (w, h) in [(1680u32, 1050u32), (1440, 900), (1366, 768), (1024, 768)] {
            let r = second_row(h, w * 4);
            assert!(r >= h && r - h < 1024);
            assert_eq!(
                (r as usize * w as usize * 4) % crate::mm::PAGE_SIZE,
                0,
                "{}x{}",
                w,
                h
            );
        }
    }
);

/// Where the second screen of a two-screen framebuffer of `mode` starts, in bytes (page
/// aligned).
pub(super) fn second_offset(mode: &ModeInfo) -> u64 {
    second_row(mode.height, mode.stride) as u64 * mode.stride as u64
}

/// A `w x h` mode with `buffers` (1 or 2) screens one above the other (virtual height; the
/// second at [`second_offset`]): the first one's CPU and bus address, and the mode of one
/// screen.
pub(super) fn allocate(w: u32, h: u32, buffers: u32) -> Result<(u64, u32, ModeInfo), MboxError> {
    // The firmware's pitch is the width in bytes for 32-bit pixels (checked below).
    let virt_h = if buffers == 2 {
        second_row(h, w * 4) + h
    } else {
        h
    };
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
    if virt.get(1).copied() != Some(virt_h) || (buffers == 2 && pitch != width * 4) {
        warn!(
            "bcm2835-fb: asked for {} buffers, the firmware gave a virtual height of {:?}",
            buffers,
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
