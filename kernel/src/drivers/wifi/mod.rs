//! WiFi: the Raspberry Pi 3's Broadcom/Cypress BCM43430 (CYW43430), on SDIO behind the Arasan
//! SDHCI (GPIO 34-39), powered through the firmware's GPIO expander (WL_ON).
//!
//! The chip is "FullMAC": its own ARM core runs Broadcom's firmware, which does 802.11 and
//! WPA2; the host loads that firmware at every boot and then talks to it with commands, events
//! and Ethernet frames. Bring-up runs in a kernel thread (`wifi`) so boot never waits for it.
//!
//! Status: phase 1 — power, SDIO bring-up, the chip's backplane clock, chip identification.

mod chip;
mod sdpcm;

use core::time::Duration;

use super::bcm2835_gpio::{self, Function, Pull};
use super::bcm2835_mbox;
use super::sdhci::Sdhci;
use crate::dtb;
use crate::{info, mm, sched, warn};

const FIRMWARE: &str = "/lib/firmware/brcm/brcmfmac43430-sdio.bin";
const NVRAM: &str = "/lib/firmware/brcm/brcmfmac43430-sdio.txt";
const CLM: &str = "/lib/firmware/brcm/brcmfmac43430-sdio.clm_blob";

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
        Err(e) => {
            warn!("wifi: firmware boot failed: {}", e);
            return;
        }
    }
    let mut bus = sdpcm::Bus::new(host, c);
    if let Err(e) = configure(&mut bus) {
        warn!("wifi: firmware setup failed: {:?}", e);
        return;
    }
    if let Err(e) = scan(&mut bus) {
        warn!("wifi: scan failed: {:?}", e);
    }
}

/// Asks the firmware who it is, loads the regulatory data, picks the events, brings it up.
fn configure(bus: &mut sdpcm::Bus) -> Result<(), sdpcm::BusError> {
    let mut ver = [0u8; 128];
    bus.get_var("ver", &mut ver)?;
    let end = ver
        .iter()
        .position(|&c| c == 0 || c == b'\n')
        .unwrap_or(ver.len());
    info!(
        "wifi: firmware {}",
        core::str::from_utf8(&ver[..end]).unwrap_or("?").trim()
    );
    let mut mac = [0u8; 6];
    bus.get_var("cur_etheraddr", &mut mac)?;
    info!(
        "wifi: MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    match crate::fs::initrd::system_file(CLM) {
        Some(clm) => load_clm(bus, clm)?,
        None => warn!(
            "wifi: no {} (regulatory data): the firmware's defaults apply",
            CLM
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
    Ok(())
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

/// One active scan of every channel ("escan"); the networks are logged.
fn scan(bus: &mut sdpcm::Bus) -> Result<(), sdpcm::BusError> {
    let mut p = [0u8; 72];
    p[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
    p[4..6].copy_from_slice(&1u16.to_le_bytes()); // action: start
    p[6..8].copy_from_slice(&0x1234u16.to_le_bytes()); // sync id
    let sp = 8;
    p[sp + 36..sp + 42].fill(0xff); // any BSSID
    p[sp + 42] = 2; // any BSS type
    for o in [44, 48, 52, 56] {
        p[sp + o..sp + o + 4].copy_from_slice(&(-1i32).to_le_bytes()); // firmware defaults
    }
    bus.set_var("escan", &p)?;
    let start = crate::time::Instant::now();
    let mut seen: alloc::vec::Vec<([u8; 6], alloc::string::String, i16, u8)> =
        alloc::vec::Vec::new();
    while start.elapsed() < Duration::from_secs(10) {
        let Some(rx) = bus.poll()? else {
            sched::sleep(Duration::from_millis(10));
            continue;
        };
        let sdpcm::Rx::Event(eth) = rx else { continue };
        let Some(ev) = sdpcm::parse_event(&eth) else {
            warn!("wifi: undecodable event frame ({} bytes)", eth.len());
            continue;
        };
        if ev.kind != sdpcm::E_ESCAN_RESULT {
            info!(
                "wifi: event {} status {} during the scan",
                ev.kind, ev.status
            );
            continue;
        }
        if ev.status != 8 {
            break; // 0: the scan is complete (anything else: aborted)
        }
        // wl_escan_result: buflen, version, sync id, count, then BSS infos.
        let d = ev.data;
        if d.len() < 12 {
            continue;
        }
        let count = u16::from_le_bytes([d[10], d[11]]) as usize;
        let mut off = 12;
        for _ in 0..count {
            let Some(b) = d.get(off..) else { break };
            if b.len() < 80 {
                break;
            }
            let len = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize;
            let mut bssid = [0u8; 6];
            bssid.copy_from_slice(&b[8..14]);
            let sl = (b[18] as usize).min(32);
            let ssid = alloc::string::String::from_utf8_lossy(&b[19..19 + sl]).into_owned();
            let chan = b[72];
            let rssi = i16::from_le_bytes([b[78], b[79]]);
            match seen.iter_mut().find(|s| s.0 == bssid) {
                Some(s) => s.2 = s.2.max(rssi),
                None => seen.push((bssid, ssid, rssi, chan)),
            }
            if len == 0 {
                break;
            }
            off += len;
        }
    }
    seen.sort_by_key(|s| -s.2);
    info!(
        "wifi: scan: {} networks in {} ms",
        seen.len(),
        start.elapsed().as_millis()
    );
    for (_, ssid, rssi, chan) in seen.iter().take(20) {
        let name = if ssid.is_empty() { "(hidden)" } else { ssid };
        info!("wifi:   {:>4} dBm  ch {:>2}  {}", rssi, chan, name);
    }
    Ok(())
}
