//! Bluetooth on the Raspberry Pi 3: the BCM43430A1 (the WiFi chip's other half) on the PL011
//! UART, HCI over H4 (protocol in the pure `vibe-bt`).
//!
//! Opt-in with `bt=on` on the kernel command line: the PL011 is the only UART that reaches the
//! chip (GPIO 32/33, RTS/CTS on 30/31), so the console gives it up ([`crate::console::release_uart`]):
//! the kernel log stays readable through `dmesg` and JTAG, the serial pins go quiet. The
//! `bluetooth` thread powers the chip (BT_ON on the firmware's GPIO expander, if the firmware
//! answers), resets it, downloads `/lib/firmware/brcm/BCM43430A1.hcd` if the system image has it
//! (the chip runs its ROM firmware otherwise), records what it is in `hwinfo` and, with
//! `btscan`, scans (LE, then classic inquiry) and logs what it finds.

mod uart;

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_bt::event::{self, Event as HciEvent};
use vibe_bt::h4::{self, Deframer, Push};
use vibe_bt::{BdAddr, cmd, hcd};

use crate::drivers::bcm2835_gpio::{self, Function, Pull};
use crate::drivers::{bcm2835_clk, bcm2835_mbox};
use crate::sync::Once;
use crate::time::Instant;
use crate::{bootargs, dtb, info, irq, mm, sched, warn};

use uart::Uart;

/// The chip's patch file, installed by xtask when the build host has it.
const FIRMWARE: &str = "/lib/firmware/brcm/BCM43430A1.hcd";
/// Firmware GPIO expander line of the Bluetooth chip's power/reset (Pi 3 Model B).
const EXPANDER_BT_ON: u32 = 0;
/// The chip's speed after reset.
const BOOT_BAUD: u32 = 115_200;
/// How long a command may take to be answered.
const CMD_TIMEOUT: Duration = Duration::from_millis(1000);
/// Devices remembered while scanning.
const MAX_FOUND: usize = 64;

static UART: Once<Uart> = Once::new();

/// Whether the Bluetooth driver takes the PL011 (asked for, on a Raspberry Pi): the console
/// then does not use it.
pub fn takes_uart() -> bool {
    bootargs::value("bt").is_some_and(|v| v == "on")
        && dtb::get()
            .find_compatible("brcm,bcm2835-gpio")
            .next()
            .is_some()
}

/// Late-init stage `bluetooth`: starts the thread.
pub fn init() {
    if !takes_uart() {
        return;
    }
    if sched::spawn("bluetooth", thread).is_err() {
        warn!("bt: cannot start the bluetooth thread");
    }
}

fn bt_irq(_intid: u32, _ctx: usize) {
    if let Some(u) = UART.get() {
        u.irq();
    }
}

fn thread() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("arm,pl011").next() else {
        warn!("bt: no PL011 in the device tree");
        return;
    };
    let (Some((pa, _)), Some(spec)) = (
        fdt.translate_reg(&node).next(),
        dtb::irq_spec(fdt, &node, 0),
    ) else {
        warn!("bt: PL011 without a reg or an interrupt");
        return;
    };
    crate::console::release_uart();
    info!("bt: the PL011 now drives the Bluetooth chip (console output: dmesg / JTAG only)");
    let Ok(regs) = mm::ioremap(pa as usize, 0x1000) else {
        warn!("bt: cannot map {:#x}", pa);
        return;
    };
    // The console's pins let go; TXD0/RXD0 to the chip on GPIO 32/33 (ALT3, pull-up on RXD), as
    // Linux's uart0_gpio32, and its 32 kHz sleep clock GPCLK2 on GPIO 43 (ALT0, gpclk2_gpio43:
    // the chip does not run without it). Only the 3B+ also wires CTS0/RTS0 (GPIO 30/31).
    let flow_control = fdt
        .root()
        .is_some_and(|r| r.is_compatible("raspberrypi,3-model-b-plus"));
    bcm2835_gpio::set_function(14..=15, Function::Input);
    bcm2835_gpio::set_function(32..=33, Function::Alt3);
    bcm2835_gpio::set_pull(32..=32, Pull::None);
    bcm2835_gpio::set_pull(33..=33, Pull::Up);
    bcm2835_gpio::set_function(43..=43, Function::Alt0);
    bcm2835_gpio::set_pull(43..=43, Pull::None);
    if flow_control {
        bcm2835_gpio::set_function(30..=31, Function::Alt3);
        bcm2835_gpio::set_pull(30..=30, Pull::Up);
        bcm2835_gpio::set_pull(31..=31, Pull::None);
    }
    // Power-cycle the chip (BT_ON low, then high) so it starts from reset at its boot speed.
    // Always end with it high: a firmware that refuses the first request may take the second.
    let off = bcm2835_mbox::set_expander_gpio(EXPANDER_BT_ON, false);
    sched::sleep(Duration::from_millis(10));
    let on = bcm2835_mbox::set_expander_gpio(EXPANDER_BT_ON, true);
    sched::sleep(Duration::from_millis(100));
    match (off, on, bcm2835_mbox::expander_gpio(EXPANDER_BT_ON)) {
        (Ok(()), Ok(()), Ok(true)) => {}
        (off, on, state) => info!(
            "bt: BT_ON power cycle: off {:?}, on {:?}, now high {:?}",
            off, on, state
        ),
    }
    let clock = bcm2835_clk::uart_clock_hz().unwrap_or(48_000_000);
    let u = UART.call_once(|| Uart::new(regs, clock, flow_control));
    u.configure(BOOT_BAUD);
    if irq::register_spec(spec, bt_irq, 0).is_err() {
        warn!("bt: UART interrupt {} already taken", spec.intid);
        return;
    }
    let mut h = Hci::new(u);
    let t = Instant::now();
    if let Err(e) = h.bring_up() {
        warn!("bt: {}", e);
        warn!("bt: UART: {}", u.describe());
        return;
    }
    info!("bt: ready in {} ms", (Instant::now() - t).as_millis());
    if bootargs::has("btscan") {
        h.scan();
    }
    let (over, errs) = u.stats();
    if over + errs + h.de.dropped > 0 {
        info!(
            "bt: receive ring overflows {}, line errors {}, bytes dropped {}",
            over, errs, h.de.dropped
        );
    }
}

/// A device seen while scanning.
struct Found {
    addr: BdAddr,
    le: bool,
    name: Option<String>,
}

struct Hci {
    u: &'static Uart,
    de: Deframer,
    found: Vec<Found>,
    /// Bytes taken from the UART's ring and not yet deframed.
    rx: [u8; 256],
    rx_at: usize,
    rx_len: usize,
}

/// An event copied out of the deframer (at most 2 + 255 bytes).
struct Owned {
    buf: [u8; 257],
    len: usize,
}

impl Owned {
    fn event(&self) -> Option<HciEvent<'_>> {
        HciEvent::parse(&self.buf[..self.len])
    }
}

impl Hci {
    fn new(u: &'static Uart) -> Self {
        Self {
            u,
            de: Deframer::new(),
            found: Vec::new(),
            rx: [0; 256],
            rx_at: 0,
            rx_len: 0,
        }
    }

    /// Reset, identity, firmware patch, identity again.
    fn bring_up(&mut self) -> Result<(), String> {
        // A chip left mid-packet by the firmware: one retry after the first reset.
        if self.command(cmd::RESET, &[]).is_err() {
            self.flush_rx();
            self.command(cmd::RESET, &[])
                .map_err(|e| alloc::format!("no answer from the chip to HCI Reset ({e})"))?;
        }
        self.identify("ROM");
        match crate::fs::initrd::system_file(FIRMWARE) {
            Some(fw) => self.patch(fw)?,
            None => info!(
                "bt: no {} in the system image: running the ROM firmware",
                FIRMWARE
            ),
        }
        // LE scanning needs the LE host feature on (Broadcom accepts it either way).
        let _ = self.command(cmd::WRITE_LE_HOST_SUPPORTED, &[1, 0]);
        Ok(())
    }

    /// Reads and logs version, address and name; records them in hwinfo.
    fn identify(&mut self, what: &str) {
        if let Ok(v) = self.command(cmd::READ_LOCAL_VERSION, &[])
            && v.len() >= 8
        {
            let hci = v[0];
            let manufacturer = u16::from_le_bytes([v[4], v[5]]);
            let subver = u16::from_le_bytes([v[6], v[7]]);
            let s = alloc::format!(
                "Bluetooth {} (HCI {}, manufacturer {}{}, LMP subversion {:#06x})",
                vibe_bt::version_name(hci),
                hci,
                manufacturer,
                if manufacturer == 15 { " Broadcom" } else { "" },
                subver
            );
            info!("bt: {} firmware: {}", what, s);
            crate::hwinfo::set("bluetooth.version", &s);
        }
        if let Ok(a) = self.command(cmd::READ_BD_ADDR, &[])
            && let Some(addr) = BdAddr::from_wire(&a)
        {
            info!("bt: address {}", addr);
            crate::hwinfo::set("bluetooth.address", &alloc::format!("{addr}"));
        }
        if let Ok(n) = self.command(cmd::READ_LOCAL_NAME, &[]) {
            let end = n.iter().position(|&b| b == 0).unwrap_or(n.len());
            if let Ok(name) = core::str::from_utf8(&n[..end])
                && !name.is_empty()
            {
                info!("bt: name \"{}\"", name);
            }
        }
        crate::hwinfo::set("bluetooth.chip", "Broadcom BCM43430A1 (UART, H4)");
        crate::hwinfo::set("bluetooth.firmware", what);
    }

    /// Downloads a `.hcd` patch, then resets into it.
    fn patch(&mut self, fw: &[u8]) -> Result<(), String> {
        let records = hcd::validate(fw)
            .map_err(|at| alloc::format!("{}: truncated record at byte {}", FIRMWARE, at))?;
        let t = Instant::now();
        self.command(cmd::BCM_DOWNLOAD_MINIDRIVER, &[])
            .map_err(|e| alloc::format!("Download Minidriver: {e}"))?;
        // The minidriver needs a moment before the first record (Linux: 50 ms).
        sched::sleep(Duration::from_millis(50));
        for r in hcd::records(fw).flatten() {
            self.command(r.opcode, r.params)
                .map_err(|e| alloc::format!("firmware record {:#06x}: {e}", r.opcode))?;
        }
        // Launch RAM restarts the chip at its boot speed.
        sched::sleep(Duration::from_millis(250));
        self.flush_rx();
        self.command(cmd::RESET, &[])
            .map_err(|e| alloc::format!("HCI Reset after the patch: {e}"))?;
        info!(
            "bt: firmware patch: {} records, {} bytes in {} ms",
            records,
            fw.len(),
            (Instant::now() - t).as_millis()
        );
        self.identify("patched");
        Ok(())
    }

    /// Sends a command and waits for its completion (or its status, for commands that only
    /// report one): the return parameters after the status byte.
    fn command(&mut self, op: u16, params: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = [0u8; cmd::MAX_H4];
        let n = cmd::h4(op, params, &mut out).ok_or("command too long")?;
        let deadline = Instant::now() + CMD_TIMEOUT;
        if !self.u.write(&out[..n], deadline) {
            return Err(String::from("the chip did not accept the command (CTS)"));
        }
        let r = self.pump(deadline, |e| {
            if let Some((o, st, ret)) = e.command_complete()
                && o == op
            {
                return Some(if st == 0 { Ok(ret.to_vec()) } else { Err(st) });
            }
            if let Some((o, st)) = e.command_status()
                && o == op
            {
                return Some(if st == 0 { Ok(Vec::new()) } else { Err(st) });
            }
            None
        });
        match r {
            Some(Ok(v)) => Ok(v),
            Some(Err(st)) => Err(alloc::format!(
                "status {:#04x} ({})",
                st,
                event::status_name(st)
            )),
            None => Err(String::from("timed out")),
        }
    }

    /// Takes events until `want` returns `Some` or `deadline`; other events go to
    /// [`Hci::other`]. Bytes after the wanted event stay for the next call.
    fn pump<R>(
        &mut self,
        deadline: Instant,
        mut want: impl FnMut(&HciEvent<'_>) -> Option<R>,
    ) -> Option<R> {
        loop {
            if self.rx_at == self.rx_len {
                self.rx_at = 0;
                self.rx_len = self.u.read(&mut self.rx);
                if self.rx_len == 0 {
                    if !self.u.wait_rx(deadline) {
                        return None;
                    }
                    continue;
                }
            }
            while self.rx_at < self.rx_len {
                let b = self.rx[self.rx_at];
                self.rx_at += 1;
                let ev = match self.de.push(b) {
                    Push::Packet(p) if p.kind == h4::EVENT && p.data.len() <= 257 => {
                        let mut o = Owned {
                            buf: [0; 257],
                            len: p.data.len(),
                        };
                        o.buf[..o.len].copy_from_slice(p.data);
                        o
                    }
                    _ => continue,
                };
                let Some(e) = ev.event() else { continue };
                if let Some(r) = want(&e) {
                    return Some(r);
                }
                self.other(&e);
            }
        }
    }

    /// Forgets everything received (after a reset that changes the chip's state).
    fn flush_rx(&mut self) {
        self.u.discard();
        self.de.reset();
        self.rx_at = 0;
        self.rx_len = 0;
    }

    /// Events nobody waits for: discoveries are logged, the rest ignored.
    fn other(&mut self, e: &HciEvent<'_>) {
        if e.code == event::HARDWARE_ERROR {
            warn!("bt: hardware error {:?}", e.params.first());
            return;
        }
        for d in e.discoveries() {
            let name = d.name().map(String::from);
            let le = d.le_event.is_some();
            let new_name = match self
                .found
                .iter()
                .position(|f| f.addr == d.addr && f.le == le)
            {
                Some(i) => {
                    let f = &mut self.found[i];
                    if f.name.is_none() && name.is_some() {
                        f.name = name.clone();
                        true
                    } else {
                        false
                    }
                }
                None if self.found.len() < MAX_FOUND => {
                    self.found.push(Found {
                        addr: d.addr,
                        le,
                        name: name.clone(),
                    });
                    true
                }
                None => false,
            };
            if new_name {
                info!(
                    "bt: found {} ({}{}){}{}{}",
                    d.addr,
                    if le { "LE" } else { "classic" },
                    match (le, d.addr_type) {
                        (true, 1) => ", random",
                        _ => "",
                    },
                    name.as_deref()
                        .map(|n| alloc::format!(" \"{}\"", n.escape_debug()))
                        .unwrap_or_default(),
                    d.kind().map(|k| alloc::format!(" {k}")).unwrap_or_default(),
                    d.rssi
                        .map(|r| alloc::format!(", {r} dBm"))
                        .unwrap_or_default(),
                );
            }
        }
    }

    /// LE scan, then classic inquiry; logs devices as they come.
    fn scan(&mut self) {
        let secs = bootargs::value("btscan")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(10)
            .clamp(1, 60);
        info!(
            "bt: scanning: LE for {} s, then classic for ~{} s",
            secs, secs
        );
        // Active scan (scan requests: names come in the responses), 60 ms every 100 ms.
        let p = cmd::le_scan_parameters(true, 160, 96);
        let le = self
            .command(cmd::LE_SET_SCAN_PARAMETERS, &p)
            .and_then(|_| self.command(cmd::LE_SET_SCAN_ENABLE, &[1, 0]));
        match le {
            Ok(_) => {
                self.pump(Instant::now() + Duration::from_secs(secs), |_| None::<()>);
                let _ = self.command(cmd::LE_SET_SCAN_ENABLE, &[0, 0]);
            }
            Err(e) => warn!("bt: LE scan: {}", e),
        }
        let le_n = self.found.iter().filter(|f| f.le).count();
        // Classic: results with RSSI and extended inquiry data (names without asking).
        let _ = self.command(cmd::WRITE_INQUIRY_MODE, &[2]);
        let len = (secs * 100 / 128).clamp(1, 0x30) as u8;
        match self.command(cmd::INQUIRY, &cmd::inquiry(len)) {
            Ok(_) => {
                let until = Instant::now() + Duration::from_millis(len as u64 * 1280 + 2000);
                self.pump(until, |e| (e.code == event::INQUIRY_COMPLETE).then_some(()));
            }
            Err(e) => warn!("bt: inquiry: {}", e),
        }
        let classic_n = self.found.len() - le_n;
        info!(
            "bt: scan done: {} LE and {} classic devices",
            le_n, classic_n
        );
        crate::hwinfo::set(
            "bluetooth.last_scan",
            &alloc::format!("{le_n} LE, {classic_n} classic devices"),
        );
    }
}
