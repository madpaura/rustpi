//! The Amlogic canvas table (A.4: 256 entries in the DMC, `amlogic,canvas`), the one owner of
//! its registers: an entry is three writes (DATAL, DATAH, ADDR with the write-enable bit and
//! the index) and a read-back of DATAH, a transaction that must not interleave with another
//! writer, the display driver's vertical-sync interrupt included. Every writer goes through
//! [`write`] under one interrupt-masking spinlock.
//!
//! Index ranges: 0x00..=0x7F are the display's (U-Boot's OSD entry 0x4E among them), 0x80..=0xFF
//! the video decoder's. [`write_decoder`] refuses anything below 0x80.
//!
//! The entry encoding is `vibe_vpu::canvas` (the display's library). Mapped on first use from
//! the device tree: the `amlogic,canvas` node (Linux's tree), else the `vpu` node's "dmc" `reg`
//! plus 0x48 (U-Boot's tree), never a constant. The display driver reaches the same registers
//! through its own mapping (its register access is a trait, so its self-tests run against
//! simulated registers) and takes this lock around each entry with [`locked`].

use vibe_fdt::Fdt;
use vibe_vpu::canvas::{self, Entry};
use vibe_vpu::regs::{CANVAS_SPAN, DMC_CAV_LUT_ADDR, DMC_CAV_LUT_DATAH, DMC_CAV_LUT_DATAL};

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};

pub const COMPATIBLE: &str = "amlogic,canvas";
/// The first index the video decoder owns.
pub const DECODER_FIRST: u8 = 0x80;
/// DMC_CAV_LUT_ADDR: read enable (bit 8), defined and unused by Linux; reading an entry back
/// through it is not verified on the hardware.
const ADDR_READ: u32 = 1 << 8;

static TABLE: Once<Option<MmioRegion>> = Once::new();
static LOCK: SpinLock<()> = SpinLock::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasError {
    /// No canvas table in the tree (not an Amlogic board).
    NoTable,
    /// An index the caller does not own.
    Index(u8),
    /// The entry cannot be encoded.
    Entry(canvas::CanvasError),
}

/// The table's registers `(address, size)` from the tree.
pub fn find(fdt: &Fdt<'_>) -> Option<(u64, u64)> {
    if let Some(n) = fdt.find_available(COMPATIBLE).next() {
        return fdt.translate_reg(&n).next();
    }
    let vpu = fdt.find_available("amlogic,meson-g12a-vpu").next()?;
    let i = vpu.prop_strs("reg-names").position(|n| n == "dmc")?;
    let (pa, len) = fdt.translate_reg(&vpu).nth(i)?;
    Some((pa + 0x48, len.checked_sub(0x48)?))
}

fn table() -> Result<&'static MmioRegion, CanvasError> {
    TABLE
        .call_once(|| {
            let (pa, len) = find(crate::dtb::get())?;
            if len < CANVAS_SPAN {
                crate::warn!("canvas: table at {:#x} only {:#x} bytes", pa, len);
                return None;
            }
            mm::ioremap(pa as usize, CANVAS_SPAN as usize).ok()
        })
        .as_ref()
        .ok_or(CanvasError::NoTable)
}

/// Whether the machine has a canvas table.
pub fn available() -> bool {
    table().is_ok()
}

/// Runs `f` under the table's lock (interrupts masked): for a writer with its own mapping of
/// these registers. `f` is the whole transaction of one entry and nothing else.
pub fn locked<R>(f: impl FnOnce() -> R) -> R {
    let _g = LOCK.lock();
    f()
}

/// Programs entry `index` with the words `(datal, datah)`.
pub fn write_words(index: u8, datal: u32, datah: u32) -> Result<(), CanvasError> {
    let t = table()?;
    let _g = LOCK.lock();
    for (r, v) in canvas::writes(index, datal, datah) {
        t.write32(r.off as usize, v);
    }
    // The read-back makes sure the writes have landed (Linux's comment).
    let _ = t.read32(DMC_CAV_LUT_DATAH.off as usize);
    Ok(())
}

/// Programs entry `index` (any owner: the caller says it owns it).
pub fn write(index: u8, e: &Entry) -> Result<(), CanvasError> {
    let (l, h) = canvas::encode(e).map_err(CanvasError::Entry)?;
    write_words(index, l, h)
}

/// Programs one of the decoder's entries (0x80 and above).
pub fn write_decoder(index: u8, e: &Entry) -> Result<(), CanvasError> {
    if index < DECODER_FIRST {
        return Err(CanvasError::Index(index));
    }
    write(index, e)
}

/// Reads entry `index` back: ADDR with the read-enable bit and the index, then DATAL/DATAH.
/// What the hardware returns there is not verified (the fact sheet's "Not verified"); used for
/// diagnostics only.
pub fn read(index: u8) -> Result<Entry, CanvasError> {
    let t = table()?;
    let _g = LOCK.lock();
    t.write32(DMC_CAV_LUT_ADDR.off as usize, ADDR_READ | index as u32);
    let l = t.read32(DMC_CAV_LUT_DATAL.off as usize);
    let h = t.read32(DMC_CAV_LUT_DATAH.off as usize);
    Ok(canvas::decode(l, h))
}

#[cfg(feature = "selftest")]
mod tests {
    use vibe_vdec::canvas as vc;

    crate::ktest!(
        fn meson_canvas_decoder_words_match_the_display_encoding() {
            // vibe-vdec's own words for its entries are the display library's encoding.
            for (addr, stride, height, endian) in [
                (0x7FC6_C000u32, 5120u32, 720u32, 0u8),
                (0x3000_0000, 1280, 736, 7),
                (0x1234_5678 & !7, 128, 96, 7),
                (0xFFFF_FFF8, 32_760, 8191, 7),
            ] {
                let mine = vc::Entry {
                    addr,
                    stride,
                    height,
                    endian,
                };
                let theirs = vibe_vpu::canvas::Entry {
                    endian: endian as u32,
                    ..vibe_vpu::canvas::Entry::linear(addr as u64, stride, height)
                };
                assert_eq!(Ok(mine.words()), vibe_vpu::canvas::encode(&theirs));
            }
            assert_eq!(
                super::write_decoder(0x7F, &vibe_vpu::canvas::Entry::linear(0, 8, 1)),
                Err(super::CanvasError::Index(0x7F))
            );
        }
    );
}
