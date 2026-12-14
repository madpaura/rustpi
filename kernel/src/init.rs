//! Boot sequence hook points.
//!
//! `kmain` (main.rs) does the fixed early bring-up on the boot CPU: console, device tree,
//! memory, interrupts, timer, PSCI, scheduler. Everything after that runs on the `init` kernel
//! thread, in the order of [`LATE_INIT`] — add your subsystem there (one line, no other edits
//! to the boot path needed). Stages run in thread context: they may sleep, spawn threads,
//! register IRQs and allocate.

use crate::time::Instant;
use crate::{bootargs, info, test};

pub struct InitStage {
    pub name: &'static str,
    pub run: fn(),
}

/// Ordered late-init stages.
pub static LATE_INIT: &[InitStage] = &[
    InitStage {
        name: "smp",
        run: crate::smp::init,
    },
    // `wdt=`: heartbeats on every CPU (so after `smp`) and the SoC watchdog. Silent without it.
    InitStage {
        name: "stall",
        run: crate::stall::init,
    },
    InitStage {
        name: "pci",
        run: crate::drivers::pci::init,
    },
    InitStage {
        name: "virtio",
        run: crate::drivers::virtio::init,
    },
    // Right after virtio-rng's stage: the M5's only entropy source, in place before storage,
    // USB and the network ask for randomness.
    InitStage {
        name: "meson-rng",
        run: || {
            crate::drivers::meson_rng::init(crate::dtb::get());
        },
    },
    InitStage {
        name: "partitions",
        run: crate::drivers::partition::init,
    },
    InitStage {
        name: "bcm2835-mbox",
        run: || {
            crate::drivers::bcm2835_mbox::init(crate::dtb::get());
        },
    },
    InitStage {
        name: "bcm2835-clk",
        run: crate::drivers::bcm2835_clk::init,
    },
    InitStage {
        name: "cpudiag",
        run: crate::arch::cpudiag::run,
    },
    InitStage {
        name: "leds",
        run: crate::drivers::leds::init,
    },
    InitStage {
        name: "sdhost",
        run: crate::drivers::sdhost::init,
    },
    // The Raspberry Pi 4's SD slot (mmc0, /data). Silent elsewhere.
    InitStage {
        name: "emmc2",
        run: crate::drivers::bcm2711_emmc2::init,
    },
    // The BPI-M5's SD slot (mmc0, /data) and eMMC (mmc1). Silent elsewhere.
    InitStage {
        name: "meson-mmc",
        run: crate::drivers::meson_mmc::init,
    },
    InitStage {
        name: "wifi",
        run: crate::drivers::wifi::init,
    },
    InitStage {
        name: "bluetooth",
        run: crate::drivers::bt::init,
    },
    InitStage {
        name: "display",
        run: crate::drivers::display::init,
    },
    InitStage {
        name: "vchiq",
        run: crate::drivers::vchiq::init,
    },
    // The M5's USB host up to live xHCI registers (power, clocks, PHYs, hub, DWC3 core), for
    // the `usb` stage after it. Silent elsewhere.
    InitStage {
        name: "dwc3",
        run: crate::drivers::dwc3::init,
    },
    InitStage {
        name: "usb",
        run: crate::drivers::usb::init,
    },
    InitStage {
        name: "bcm2835-rng",
        run: || {
            crate::drivers::bcm2835_rng::init(crate::dtb::get());
            crate::drivers::bcm2711_rng200::init(crate::dtb::get());
        },
    },
    InitStage {
        name: "rtc",
        run: crate::drivers::rtc::init,
    },
    // The M5's wired Ethernet: registers eth0 (link down) before `net` picks its device; the
    // slow part (PHY reset, autonegotiation) runs on its own thread. Silent elsewhere.
    InitStage {
        name: "dwmac",
        run: crate::drivers::dwmac::init,
    },
    // The Raspberry Pi 4's wired Ethernet, the same way. Silent elsewhere.
    InitStage {
        name: "genet",
        run: crate::drivers::genet::init,
    },
    // The Raspberry Pi 4's H.265 decoder block. Silent elsewhere.
    InitStage {
        name: "hevc",
        run: crate::drivers::hevc_dec::init,
    },
    InitStage {
        name: "net",
        run: crate::net::init,
    },
    InitStage {
        name: "proc",
        run: crate::proc::init,
    },
    // The M5's H.264 decoder: the media pool and the interrupts (the decoder stays powered
    // down); after `proc`, which mounts the system image its firmware comes from. Silent elsewhere.
    InitStage {
        name: "meson-vdec",
        run: crate::drivers::meson_vdec::init,
    },
];

/// Body of the `init` kernel thread.
pub fn init_thread_main() {
    for stage in LATE_INIT {
        let t = Instant::now();
        (stage.run)();
        crate::debug!(
            "init: stage '{}' done in {} us",
            stage.name,
            t.elapsed().as_micros()
        );
    }
    info!(
        "init: boot complete at {} ms",
        Instant::now().as_nanos() / 1_000_000
    );
    if bootargs::has("test") {
        test::run_all();
    }
    crate::proc::start_init();
}
