//! Bluetooth on the Raspberry Pi 3: the BCM43430A1 (the WiFi chip's other half) on the PL011
//! UART, HCI over H4 (protocol in the pure `vibe-bt`).
//!
//! Opt-in with `bt=on` on the kernel command line: the PL011 is the only UART that reaches the
//! chip (GPIO 32/33, RTS/CTS on 30/31), so the console gives it up ([`crate::console::release_uart`]):
//! the kernel log stays readable through `dmesg` and JTAG, the serial pins go quiet. The
//! `bluetooth` thread powers the chip (BT_ON on the firmware's GPIO expander), resets it, gives
//! it the board's address, downloads `/lib/firmware/brcm/BCM43430A1.hcd` if the system image has
//! it (the chip runs its ROM firmware otherwise) and records what it is in `hwinfo` ([`hci`]);
//! then the host ([`host`]) serves the `BT` system call: scanning, pairing LE keyboards and mice
//! (HID over GATT) and reconnecting the paired ones, whose input joins the kernel input stream.

pub mod audio;
pub mod mic;
mod bond;
mod hci;
mod host;
mod uart;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::{BtAddr, BtDevice, BtStatus, bt};

use crate::drivers::bcm2835_gpio::{self, Function, Pull};
use crate::drivers::{bcm2835_clk, bcm2835_mbox};
use crate::object::{Error, KResult};
use crate::sync::{Once, SpinLock};
use crate::time::Instant;
use crate::{bootargs, dtb, info, irq, mm, sched, warn};

use hci::{BOOT_BAUD, Hci};
use uart::Uart;

/// Firmware GPIO expander line of the Bluetooth chip's power/reset (Pi 3 Model B).
const EXPANDER_BT_ON: u32 = 0;

static UART: Once<Uart> = Once::new();

/// Whether the Bluetooth driver takes the PL011 (asked for, on a Raspberry Pi): the console
/// then does not use it.
pub fn takes_uart() -> bool {
    bootargs::value("bt").is_some_and(|v| v == "on")
        && bcm2835_gpio::node(dtb::get()).is_some()
}

/// Bring-up attempts before Bluetooth is left off until the next boot.
const BRING_UP_TRIES: u32 = 3;

/// Power-cycles the chip (BT_ON low, then high) so it starts from reset at its boot speed.
/// Always ends with it high: a firmware that refuses the first request may take the second.
fn power_cycle() {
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
    let Some(node) = fdt.find_available("arm,pl011").next() else {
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
    // the chip does not run without it). Only the 3B+ and the Pi 4 also wire CTS0/RTS0 (GPIO
    // 30/31). On the Pi 4 GPIO 43 is the boot EEPROM's SPI chip select (`SPIFLASH_CE_N`): left
    // alone (its chip has the clock it needs).
    let flow_control = is_cyw43455();
    let pi4 = is_pi4();
    // Inputs, not reserved: with the PL011 on the chip, GPIO 14/15 are free (the mini UART for
    // programs, `UART_OPEN`, or plain GPIO).
    bcm2835_gpio::set_output(14, false);
    bcm2835_gpio::set_output(15, false);
    bcm2835_gpio::set_function(32..=33, Function::Alt3);
    bcm2835_gpio::set_pull(32..=32, Pull::None);
    bcm2835_gpio::set_pull(33..=33, Pull::Up);
    if !pi4 {
        bcm2835_gpio::set_function(43..=43, Function::Alt0);
        bcm2835_gpio::set_pull(43..=43, Pull::None);
    }
    if flow_control {
        bcm2835_gpio::set_function(30..=31, Function::Alt3);
        bcm2835_gpio::set_pull(30..=30, Pull::Up);
        bcm2835_gpio::set_pull(31..=31, Pull::None);
    }
    let clock = bcm2835_clk::uart_clock_hz().unwrap_or(48_000_000);
    let u = UART.call_once(|| Uart::new(regs, clock, flow_control));
    // Shared: the Pi 4's other PL011s (UART2..5, `bcm2711_pl011`) use the same line.
    if irq::register_shared(spec, bt_irq, 0).is_err() {
        warn!("bt: UART interrupt {} already taken", spec.intid);
        return;
    }
    // The chip sometimes stops answering during bring-up (on the Pi 4, once, right after its
    // patch, while the WiFi half of the same chip was starting): start again from a power
    // cycle, a few times, as the WiFi driver does.
    let t = Instant::now();
    let mut attempt = 0;
    let h = loop {
        attempt += 1;
        power_cycle();
        u.configure(BOOT_BAUD);
        let mut h = Hci::new(u);
        match h.bring_up() {
            Ok(()) => break h,
            Err(e) => {
                warn!("bt: {}", e);
                warn!("bt: UART: {}", u.describe());
                if attempt >= BRING_UP_TRIES {
                    return;
                }
                warn!(
                    "bt: starting again (attempt {} of {})",
                    attempt + 1,
                    BRING_UP_TRIES
                );
            }
        }
    };
    info!("bt: ready in {} ms", (Instant::now() - t).as_millis());
    let _ = SHARED.call_once(Shared::default);
    host::Host::new(h).run()
}

/// What the `BT` system call sees and asks: the host thread publishes a snapshot after every
/// turn of its loop and takes requests from the queue.
pub struct Shared {
    inner: SpinLock<SharedInner>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            inner: SpinLock::new(SharedInner::default()),
        }
    }
}

#[derive(Default)]
struct SharedInner {
    status: BtStatus,
    devices: Vec<BtDevice>,
    requests: VecDeque<Request>,
}

/// A request from userspace.
pub enum Request {
    Scan(bool),
    Pair(BtAddr),
    Forget(BtAddr),
}

static SHARED: Once<Shared> = Once::new();

/// Whether Bluetooth is up (the host thread runs).
pub fn present() -> bool {
    SHARED.get().is_some()
}

/// Wakes the host thread (a request or audio frames arrived).
pub(crate) fn kick() {
    if let Some(u) = UART.get() {
        u.kick();
    }
}

/// The current status (`STATE_ABSENT` without Bluetooth).
pub fn status() -> BtStatus {
    SHARED
        .get()
        .map(|s| s.inner.lock().status)
        .unwrap_or_default()
}

/// Paired devices, then those seen by the last scan.
pub fn devices() -> Vec<BtDevice> {
    SHARED
        .get()
        .map(|s| s.inner.lock().devices.clone())
        .unwrap_or_default()
}

/// Queues a request for the host thread. `NET_DOWN` without Bluetooth, `BUSY` for a pairing
/// while another is in progress.
pub fn submit(r: Request) -> KResult<()> {
    let s = SHARED.get().ok_or(Error::NET_DOWN)?;
    {
        let mut i = s.inner.lock();
        if let Request::Pair(_) = r
            && matches!(
                i.status.pair_phase,
                bt::PAIR_CONNECTING | bt::PAIR_PAIRING | bt::PAIR_PASSKEY | bt::PAIR_DISCOVERING
            )
        {
            return Err(Error::BUSY);
        }
        if i.requests.len() >= 16 {
            return Err(Error::LIMIT);
        }
        if let Request::Pair(a) = r {
            // Seen at once: a caller reading the status right after must not take the last
            // pairing's outcome for this one's (and a second request is BUSY meanwhile).
            i.status.pair_addr = a;
            i.status.pair_phase = bt::PAIR_CONNECTING;
            i.status.reason = bt::REASON_NONE;
            i.status.passkey = 0;
        }
        i.requests.push_back(r);
    }
    if let Some(u) = UART.get() {
        u.kick();
    }
    Ok(())
}

impl Shared {
    fn publish(&self, status: BtStatus, devices: Vec<BtDevice>) {
        let mut i = self.inner.lock();
        i.status = status;
        i.devices = devices;
    }

    fn take_request(&self) -> Option<Request> {
        self.inner.lock().requests.pop_front()
    }
}

/// The Raspberry Pi 3 Model B+ (its CYW43455's Bluetooth half, flow control wired):
/// experimental.
pub(super) fn is_b_plus() -> bool {
    crate::dtb::get()
        .root()
        .is_some_and(|r| r.is_compatible("raspberrypi,3-model-b-plus"))
}

/// The Raspberry Pi 4 Model B (the same CYW43455 as the B+, flow control wired): experimental.
pub(super) fn is_pi4() -> bool {
    crate::dtb::get()
        .root()
        .is_some_and(|r| r.is_compatible("raspberrypi,4-model-b"))
}

/// A board whose Bluetooth is the CYW43455 (BCM4345C0 patch, CTS/RTS wired).
pub(super) fn is_cyw43455() -> bool {
    is_b_plus() || is_pi4()
}
