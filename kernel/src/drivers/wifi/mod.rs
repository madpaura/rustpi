//! WiFi: the Raspberry Pi 3's Broadcom/Cypress BCM43430 (CYW43430), on SDIO behind the Arasan
//! SDHCI (GPIO 34-39), powered through the firmware's GPIO expander (WL_ON).
//!
//! The chip is "FullMAC": its own ARM core runs Broadcom's firmware, which does 802.11 and
//! WPA2; the host loads that firmware at every boot and then talks to it with commands, events
//! and Ethernet frames. Bring-up runs in a kernel thread (`wifi`) so boot never waits for it.
//!
//! Status: phase 1 — power, SDIO bring-up, the chip's backplane clock, chip identification.

mod chip;

use core::time::Duration;

use super::bcm2835_gpio::{self, Function, Pull};
use super::bcm2835_mbox;
use super::sdhci::Sdhci;
use crate::dtb;
use crate::{info, mm, sched, warn};

const FIRMWARE: &str = "/lib/firmware/brcm/brcmfmac43430-sdio.bin";
const NVRAM: &str = "/lib/firmware/brcm/brcmfmac43430-sdio.txt";

/// Firmware GPIO expander line of the WiFi chip's power/reset (Pi 3 Model B).
const EXPANDER_WL_ON: u32 = 1;

/// Late init: if this is a Pi with the Arasan controller, start the `wifi` thread.
pub fn init() {
    let fdt = dtb::get();
    // The firmware's tree has the controller as "brcm,bcm2835-mmc" (`mmcnr`, enabled for the
    // WiFi chip); mainline calls it "brcm,bcm2835-sdhci".
    let node = ["brcm,bcm2835-mmc", "brcm,bcm2835-sdhci"]
        .iter()
        .flat_map(|c| fdt.find_compatible(c))
        .find(|n| {
            n.prop_str("status")
                .is_none_or(|s| s == "okay" || s == "ok")
        });
    let Some(node) = node else { return };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("wifi: controller without a translatable reg");
        return;
    };
    if !bcm2835_mbox::available() {
        return;
    }
    if sched::spawn("wifi", move || thread(pa as usize)).is_err() {
        warn!("wifi: cannot start the wifi thread");
    }
}

fn thread(pa: usize) {
    let Ok(regs) = mm::ioremap(pa, 0x100) else {
        warn!("wifi: cannot map {:#x}", pa);
        return;
    };
    // SDIO lines to the Arasan controller: clock, command, 4 data (ALT3); pull-ups on all but
    // the clock.
    bcm2835_gpio::set_function(34..=39, Function::Alt3);
    bcm2835_gpio::set_pull(34..=34, Pull::None);
    bcm2835_gpio::set_pull(35..=39, Pull::Up);
    // Power-cycle the chip (WL_ON low, then high) so it starts from reset.
    if let Err(e) = bcm2835_mbox::set_expander_gpio(EXPANDER_WL_ON, false) {
        // Seen on a Pi 3 Model B: the firmware leaves the tag unanswered (and QEMU has no
        // expander). The chip is then used as the firmware left it: powered (the probe below
        // tells).
        info!(
            "wifi: no power cycle through WL_ON ({:?}): chip used as the firmware left it",
            e
        );
    }
    sched::sleep(Duration::from_millis(20));
    let _ = bcm2835_mbox::set_expander_gpio(EXPANDER_WL_ON, true);
    sched::sleep(Duration::from_millis(150));
    let base = super::bcm2835_clk::emmc_clock_hz().unwrap_or(50_000_000);
    let mut host = Sdhci::new(regs, base);
    let functions = match host.init_sdio() {
        Ok(n) => n,
        Err(e) => {
            info!("wifi: no SDIO device ({:?})", e);
            return;
        }
    };
    info!(
        "wifi: SDIO device with {} function(s) (SDHCI v{}, base clock {} MHz)",
        functions,
        host.version() + 1,
        base / 1_000_000
    );
    let mut c = match chip::Chip::attach(&mut host) {
        Ok(c) => {
            info!(
                "wifi: Broadcom chip {} rev {} (id {:#x})",
                c.id, c.rev, c.raw_id
            );
            c
        }
        Err(e) => {
            warn!("wifi: chip bring-up failed: {}", e);
            return;
        }
    };
    if c.id != 43430 {
        warn!("wifi: only the BCM43430 is supported");
        return;
    }
    // The firmware files come with the system image (xtask installs them for the Pi).
    let mut fw = None;
    for _ in 0..100 {
        fw = crate::fs::initrd::system_file(FIRMWARE).zip(crate::fs::initrd::system_file(NVRAM));
        if fw.is_some() || crate::fs::initrd::system_file("/bin/init").is_some() {
            break;
        }
        sched::sleep(Duration::from_millis(50)); // the image is not mounted yet
    }
    let Some((firmware, nvram)) = fw else {
        warn!("wifi: no {} / {} in the system image", FIRMWARE, NVRAM);
        return;
    };
    let t = crate::time::Instant::now();
    match c.boot(&mut host, firmware, nvram) {
        Ok(()) => info!(
            "wifi: firmware running ({} KiB loaded in {} ms)",
            firmware.len() / 1024,
            t.elapsed().as_millis()
        ),
        Err(e) => warn!("wifi: firmware boot failed: {}", e),
    }
}
