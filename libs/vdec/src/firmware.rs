//! The H.264 firmware file `meson/vdec/g12a_h264.bin` (B.2): 36 864 bytes, a 16 KiB image for
//! the decoder's AMRISC processor (loaded into its instruction memory by DMA) followed by a
//! 20 KiB "extended firmware" that stays in RAM for the session.

/// Where the kernel reads it (the system image of the Amlogic boards).
pub const PATH: &str = "/lib/firmware/meson/vdec/g12a_h264.bin";
pub const SIZE: usize = 36_864;
pub const IMEM_SIZE: usize = 16_384;
pub const EXT_SIZE: usize = SIZE - IMEM_SIZE;
/// IMEM_DMA_COUNT: the image in 32-bit words.
pub const IMEM_WORDS: u32 = (IMEM_SIZE / 4) as u32;
/// SHA-256 of the tested file (`firmware/amlogic/SHA256SUMS`).
pub const SHA256: [u8; 32] = [
    0xed, 0x20, 0x14, 0xed, 0xb5, 0xb7, 0x59, 0x65, 0x49, 0x56, 0xb8, 0x29, 0x77, 0x01, 0x81, 0xb4,
    0x6e, 0xfb, 0x91, 0xc6, 0x8a, 0x2e, 0x6c, 0x65, 0x10, 0xc3, 0x54, 0xff, 0xdc, 0xbe, 0x1a, 0x0a,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwError {
    /// Not 36 864 bytes long.
    Size(usize),
    /// One half is all zeros or all ones (an empty or erased file).
    Blank,
}

/// The two halves.
#[derive(Clone, Copy, Debug)]
pub struct Firmware<'a> {
    pub imem: &'a [u8],
    pub ext: &'a [u8],
}

/// Checks the file's shape and splits it. (The kernel also compares its SHA-256 with
/// [`SHA256`] and logs a different file: a newer release may work.)
pub fn split(bytes: &[u8]) -> Result<Firmware<'_>, FwError> {
    if bytes.len() != SIZE {
        return Err(FwError::Size(bytes.len()));
    }
    let (imem, ext) = bytes.split_at(IMEM_SIZE);
    let blank = |b: &[u8]| b.iter().all(|&x| x == 0) || b.iter().all(|&x| x == 0xFF);
    if blank(imem) || blank(ext) {
        return Err(FwError::Blank);
    }
    Ok(Firmware { imem, ext })
}
