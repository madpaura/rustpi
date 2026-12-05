//! The SIMD paths against their scalar originals: the graphics library's NEON row kernels
//! (`vibe_gfx::kernels`), ChaCha20's four-block NEON path and the CRC32 instructions. Each
//! must give exactly what the scalar code gives.

use crate::{Test, check};

pub static TESTS: &[Test] = &[
    Test {
        name: "neon::gfx_kernels_match_scalar",
        f: gfx_kernels_match_scalar,
    },
    Test {
        name: "neon::chacha20_matches_scalar",
        f: chacha20_matches_scalar,
    },
    Test {
        name: "neon::crc32_instructions_match_table",
        f: crc32_instructions_match_table,
    },
];

fn gfx_kernels_match_scalar() {
    check!(vibe_gfx::kernels::NEON, "vibe-gfx built without NEON");
    let r = vibe_gfx::kernels::neon_check(3000);
    check!(r.is_ok(), "{:?}", r);
}

fn chacha20_matches_scalar() {
    let r = vibe_crypto::cipher::chacha20::neon_check(400);
    check!(r.is_ok(), "{:?}", r);
}

fn crc32_instructions_match_table() {
    use vibe_flate::crc32::Crc32;
    let mut seed = 0x2545_f491u32;
    let mut data = alloc::vec![0u8; 5000];
    for round in 0..200 {
        for b in data.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *b = seed as u8;
        }
        let len = (seed % 5000) as usize;
        let (mut hw, mut table) = (Crc32::new(), Crc32::new());
        // Two pieces, so the state carries between calls.
        let cut = len / 2;
        hw.update(&data[..cut]);
        hw.update(&data[cut..len]);
        table.update_table(&data[..cut]);
        table.update_table(&data[cut..len]);
        check!(
            hw.value() == table.value(),
            "round {round}, {len} bytes: {:08x} != {:08x}",
            hw.value(),
            table.value()
        );
    }
    // The well-known check value.
    check!(vibe_flate::crc32::crc32(b"123456789") == 0xcbf4_3926);
}
