//! The graphics library's NEON row kernels against their scalar originals (`vibe_gfx::kernels`):
//! the drawing must be pixel-identical whichever path runs.

use crate::{Test, check};

pub static TESTS: &[Test] = &[Test {
    name: "neon::gfx_kernels_match_scalar",
    f: gfx_kernels_match_scalar,
}];

fn gfx_kernels_match_scalar() {
    check!(vibe_gfx::kernels::NEON, "vibe-gfx built without NEON");
    let r = vibe_gfx::kernels::neon_check(3000);
    check!(r.is_ok(), "{:?}", r);
}
