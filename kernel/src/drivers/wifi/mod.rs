//! WiFi: the Raspberry Pi 3's Broadcom/Cypress BCM43430 (CYW43430; the Model B+'s CYW43455,
//! experimental: see `chip`), on SDIO behind the Arasan
//! SDHCI (GPIO 34-39), powered through the firmware's GPIO expander (WL_ON).
//!
//! The chip is "FullMAC": its own ARM core runs Broadcom's firmware, which does 802.11 and
//! WPA2; the host loads that firmware at every boot and then talks to it with commands, events
//! and Ethernet frames. Bring-up runs in a kernel thread (`wifi`) so boot never waits for it.
//!
//! The `wifi` thread brings the chip up (power, SDIO, firmware download, configuration), then
//! becomes the driver thread of `wlan0` ([`dev`]).

mod chip;
mod dev;
mod sdpcm;

pub use dev::Wlan;

use core::time::Duration;

use super::bcm2835_gpio::{self, Function, Pull};
use super::bcm2835_mbox;
use super::sdhci::Sdhci;
use crate::dtb;
use crate::{info, mm, sched, warn};

/// A chip's files in the system image: firmware, radio calibration (NVRAM), regulatory data.
struct Files {
    firmware: &'static str,
    nvram: &'static str,
    clm: &'static str,
}

const FILES_43430: Files = Files {
    firmware: "/lib/firmware/brcm/brcmfmac43430-sdio.bin",
    nvram: "/lib/firmware/brcm/brcmfmac43430-sdio.txt",
    clm: "/lib/firmware/brcm/brcmfmac43430-sdio.clm_blob",
};
const FILES_43455: Files = Files {
    firmware: "/lib/firmware/brcm/brcmfmac43455-sdio.bin",
    nvram: "/lib/firmware/brcm/brcmfmac43455-sdio.txt",
    clm: "/lib/firmware/brcm/brcmfmac43455-sdio.clm_blob",
};
/// The Pi 4's: the same chip and firmware, its own calibration (with the B+'s, the chip's HT
/// clock never comes up).
const FILES_43455_PI4: Files = Files {
    nvram: "/lib/firmware/brcm/brcmfmac43455-sdio.raspberrypi,4-model-b.txt",
    ..FILES_43455
};

/// Firmware GPIO expander line of the WiFi chip's power/reset (Pi 3 Model B).
const EXPANDER_WL_ON: u32 = 1;

/// Late init: if this is a Pi with the Arasan controller, start the `wifi` thread.
pub fn init() {
    let fdt = dtb::get();
    // The firmware's tree has the controller as "brcm,bcm2835-mmc" (`mmcnr`, enabled for the
    // WiFi chip); mainline calls it "brcm,bcm2835-sdhci".
    let node = ["brcm,bcm2835-mmc", "brcm,bcm2835-sdhci"]
        .iter()
        .find_map(|c| fdt.find_available(c).next());
    let Some(node) = node else { return };
    let Some((pa, _)) = fdt.translate_reg(&node).next() else {
        warn!("wifi: controller without a translatable reg");
        return;
    };
    if !bcm2835_mbox::available() {
        return;
    }
    let irq = dtb::irq_spec(fdt, &node, 0);
    if sched::spawn("wifi", move || thread(pa as usize, irq)).is_err() {
        warn!("wifi: cannot start the wifi thread");
    }
}

fn thread(pa: usize, irq: Option<dtb::IrqSpec>) {
    let Ok(regs) = mm::ioremap(pa, 0x100) else {
        warn!("wifi: cannot map {:#x}", pa);
        return;
    };
    // SDIO lines to the Arasan controller: clock, command, 4 data (ALT3); pull-ups on all but
    // the clock.
    bcm2835_gpio::set_function(34..=39, Function::Alt3);
    bcm2835_gpio::set_pull(34..=34, Pull::None);
    bcm2835_gpio::set_pull(35..=39, Pull::Up);
    // The chip sometimes stops answering during bring-up (an SDIO command times out): start
    // again from a power cycle and a fresh firmware download, a few times.
    let mut attempt = 0;
    let (bus, mac) = loop {
        attempt += 1;
        match bring_up(regs) {
            Ok(x) => break x,
            Err(Fatal::No) if attempt < BRING_UP_TRIES => {
                warn!(
                    "wifi: starting again (attempt {} of {})",
                    attempt + 1,
                    BRING_UP_TRIES
                );
                sched::sleep(Duration::from_millis(200));
            }
            Err(_) => return,
        }
    };
    // The chip's interrupt: functions 1 and 2 and the master enable (CCCR), then the
    // controller's line.
    let irq = irq.filter(|_| bus.h.cmd52_write(0, CCCR_INT_ENABLE, 0x07).is_ok());
    let Ok(wlan) = WLAN.set(Wlan::new(bus, mac, irq.is_some())) else {
        return; // only this thread sets it
    };
    let irq_ok = irq.is_some_and(|spec| {
        // Shared on the Pi 4 with the SD card's EMMC2 (one GIC line for both controllers).
        crate::irq::register_shared(spec, on_irq, wlan as *const Wlan as usize).is_ok()
    });
    if irq_ok {
        wlan.irq_installed();
    } else if irq.is_some() {
        warn!("wifi: cannot use the controller's interrupt: polling");
    }
    super::net::register(wlan);
    // The saved network, once /data is mounted (in its own thread: this one drives the
    // device).
    let _ = sched::spawn("wifi-auto", || {
        if let Some(w) = get() {
            w.autoconnect();
        }
    });
    if crate::bootargs::has("wifiscan") {
        // Test aid: one scan at boot (firmware events, hence card interrupts, without a UI).
        let _ = sched::spawn("wifi-scan", || {
            if let Some(w) = get() {
                match w.scan() {
                    Ok(v) => info!("wifi: boot scan: {} networks", v.len()),
                    Err(e) => warn!("wifi: boot scan failed: {:?}", e),
                }
            }
        });
    }
    info!(
        "wifi: wlan0 ready ({})",
        if irq_ok { "interrupt driven" } else { "polled" }
    );
    wlan.run();
}

/// Bring-up attempts before WiFi is given up for this boot.
const BRING_UP_TRIES: u32 = 3;

/// Why a bring-up attempt stopped: `No` is worth another attempt (the chip did not answer),
/// `Yes` is not (no device, another chip, no firmware files).
enum Fatal {
    Yes,
    No,
}

/// Powers the chip up from reset, downloads its firmware and configures it.
fn bring_up(regs: crate::mm::mmio::MmioRegion) -> Result<(sdpcm::Bus, [u8; 6]), Fatal> {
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
            return Err(Fatal::Yes);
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
                c.name(),
                c.rev,
                c.raw_id
            );
            let experimental = if c.id == chip::ID_4345 {
                ", experimental"
            } else {
                ""
            };
            crate::hwinfo::set(
                "wifi.chip",
                &alloc::format!(
                    "Broadcom/Cypress BCM{} rev {} (SDIO{})",
                    c.name(),
                    c.rev,
                    experimental
                ),
            );
            c
        }
        Err(e) => {
            warn!("wifi: chip bring-up failed: {}", e);
            return Err(Fatal::No);
        }
    };
    let files = match (c.id, c.cpu) {
        (chip::ID_43430, chip::Cpu::Cm3) => &FILES_43430,
        (chip::ID_4345, chip::Cpu::Cr4) => {
            let pi4 = dtb::get()
                .root()
                .is_some_and(|r| r.is_compatible("raspberrypi,4-model-b"));
            if pi4 {
                &FILES_43455_PI4
            } else {
                warn!("wifi: CYW43455 (Raspberry Pi 3 B+): experimental support");
                &FILES_43455
            }
        }
        _ => {
            warn!("wifi: BCM{} is not supported (BCM43430, CYW43455)", c.name());
            return Err(Fatal::Yes);
        }
    };
    // The firmware files come with the system image (xtask installs them for the Pi).
    let mut fw = None;
    for _ in 0..100 {
        fw = crate::fs::initrd::system_file(files.firmware)
            .zip(crate::fs::initrd::system_file(files.nvram));
        if fw.is_some() || crate::fs::initrd::system_file("/bin/init").is_some() {
            break;
        }
        sched::sleep(Duration::from_millis(50)); // the image is not mounted yet
    }
    let Some((firmware, nvram)) = fw else {
        warn!(
            "wifi: no {} / {} in the system image",
            files.firmware, files.nvram
        );
        return Err(Fatal::Yes);
    };
    let t = crate::time::Instant::now();
    match c.boot(&mut host, firmware, nvram) {
        Ok(()) => info!(
            "wifi: firmware running ({} KiB loaded in {} ms)",
            firmware.len() / 1024,
            t.elapsed().as_millis()
        ),
        Err(e) => {
            warn!("wifi: firmware boot failed: {}", e);
            return Err(Fatal::No);
        }
    }
    let mut bus = sdpcm::Bus::new(host, c);
    match configure(&mut bus, files.clm) {
        Ok(m) => Ok((bus, m)),
        Err(e) => {
            warn!("wifi: firmware setup failed: {:?}", e);
            Err(Fatal::No)
        }
    }
}

/// CCCR interrupt enable: bit 0 master, bit n function n.
const CCCR_INT_ENABLE: u32 = 0x04;

fn on_irq(_intid: u32, ctx: usize) {
    // SAFETY: `ctx` is the `&'static Wlan` registered with this handler.
    let w = unsafe { &*(ctx as *const Wlan) };
    w.on_irq();
}

static WLAN: crate::sync::Once<Wlan> = crate::sync::Once::new();

/// The WiFi interface, once its firmware runs.
pub fn get() -> Option<&'static Wlan> {
    WLAN.get()
}

/// Asks the firmware who it is, loads the regulatory data, picks the events, brings it up.
fn configure(bus: &mut sdpcm::Bus, clm_path: &str) -> Result<[u8; 6], sdpcm::BusError> {
    let mut ver = [0u8; 128];
    bus.get_var("ver", &mut ver)?;
    let end = ver
        .iter()
        .position(|&c| c == 0 || c == b'\n')
        .unwrap_or(ver.len());
    let ver_s = core::str::from_utf8(&ver[..end]).unwrap_or("?").trim();
    info!("wifi: firmware {}", ver_s);
    crate::hwinfo::set("wifi.firmware", ver_s);
    let mut mac = [0u8; 6];
    bus.get_var("cur_etheraddr", &mut mac)?;
    info!(
        "wifi: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    match crate::fs::initrd::system_file(clm_path) {
        Some(clm) => load_clm(bus, clm)?,
        None => warn!(
            "wifi: no {} (regulatory data): the firmware's defaults apply",
            clm_path
        ),
    }
    use sdpcm::*;
    let mask = event_mask(&[
        E_SET_SSID,
        E_AUTH,
        E_DEAUTH,
        E_DEAUTH_IND,
        E_ASSOC,
        E_DISASSOC,
        E_DISASSOC_IND,
        E_LINK,
        E_PSK_SUP,
        E_ESCAN_RESULT,
    ]);
    bus.set_var("event_msgs", &mask)?;
    bus.set_u32(WLC_UP, 0)?;
    // No power saving: the default lets the radio doze between beacons (~100 ms), and every
    // exchange waits for its next wake-up (a download crawls at a few hundred bytes/s). The
    // Pi runs on mains power.
    bus.set_u32(WLC_SET_PM, 0)?;
    // One frame per transfer: the firmware's receive superframes ("glom", SDPCM channel 3) are
    // not decoded here.
    match bus.set_var_u32("bus:rxglom", 0) {
        Ok(()) => info!("wifi: receive glomming off"),
        Err(e) => warn!("wifi: cannot turn receive glomming off: {:?}", e),
    }
    Ok(mac)
}

/// Hands the CLM blob to the firmware in chunks ("clmload": a download header per chunk).
fn load_clm(bus: &mut sdpcm::Bus, clm: &[u8]) -> Result<(), sdpcm::BusError> {
    const CHUNK: usize = 1400;
    const HANDLER_VER: u16 = 1 << 12;
    const BEGIN: u16 = 0x2;
    const END: u16 = 0x4;
    const TYPE_CLM: u16 = 2;
    let n = clm.len().div_ceil(CHUNK);
    for (i, part) in clm.chunks(CHUNK).enumerate() {
        let mut flag = HANDLER_VER;
        if i == 0 {
            flag |= BEGIN;
        }
        if i + 1 == n {
            flag |= END;
        }
        let mut v = alloc::vec::Vec::with_capacity(12 + part.len());
        v.extend_from_slice(&flag.to_le_bytes());
        v.extend_from_slice(&TYPE_CLM.to_le_bytes());
        v.extend_from_slice(&(part.len() as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(part);
        bus.set_var("clmload", &v)?;
    }
    let mut st = [0u8; 4];
    bus.get_var("clmload_status", &mut st)?;
    let st = u32::from_le_bytes(st);
    if st != 0 {
        warn!("wifi: regulatory data refused (status {})", st);
    }
    Ok(())
}
