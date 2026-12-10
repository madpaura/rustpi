//! Network interface devices: the [`NetDevice`] trait and a registry the network subsystem
//! (`crate::net`) takes its interface from. Backed by virtio-net.
//!
//! Both directions are interrupt driven: a device calls [`wake`] (from its IRQ handler) when frames arrived, transmit room came back after
//! the queue was full, or the link changed. All frame handling happens in the network
//! thread, never in IRQ context. Received frames that find no buffer are dropped by the
//! device (QEMU counts them); transmits that find the ring full are refused (`tx_slot`
//! returns `None`) and the stack retries once room comes back.

use crate::sync::SpinLock;
use alloc::vec::Vec;

pub trait NetDevice: Send + Sync {
    fn name(&self) -> &str;
    fn mac(&self) -> [u8; 6];
    /// Carrier (link status); always true for devices that cannot tell.
    fn link_up(&self) -> bool;
    /// Largest frame payload (IP packet) the device carries.
    fn mtu(&self) -> usize;
    /// Hands every received frame (Ethernet header first) to `f`, at most `budget` of
    /// them, and returns how many. Called by one thread at a time.
    fn receive(&self, budget: usize, f: &mut dyn FnMut(&[u8])) -> usize;
    /// Reserves a buffer for one outgoing frame: `(pointer, capacity >= 1514)`, or `None`
    /// while the transmit ring is full ([`wake`] runs once room is back). Calling it again
    /// without [`tx_commit`](Self::tx_commit) returns the same buffer. The buffer belongs
    /// to the caller until `tx_commit`; callers serialise (the network stack lock), and
    /// whoever turns the pointer into a slice must not keep it past `tx_commit`.
    fn tx_slot(&self) -> Option<(*mut u8, usize)>;
    /// Queues the first `len` bytes of the buffer from `tx_slot`; sent at the next
    /// [`tx_flush`](Self::tx_flush).
    fn tx_commit(&self, len: usize);
    /// Notifies the device of committed frames (one doorbell for a batch).
    fn tx_flush(&self);
    /// Frames dropped by the driver itself (ring overflow, oversized).
    fn rx_dropped(&self) -> u64;
    /// A WiFi device (for the wired/WiFi preference).
    fn wireless(&self) -> bool {
        false
    }
}

static DEVICES: SpinLock<Vec<&'static dyn NetDevice>> = SpinLock::new(Vec::new());

/// A name for one more wired device: `eth0`, then `eth1`... (a USB adapter beside the board's).
pub fn next_wired_name() -> alloc::string::String {
    let n = DEVICES
        .lock()
        .iter()
        .filter(|d| d.name().starts_with("eth"))
        .count();
    alloc::format!("eth{n}")
}

pub fn register(dev: &'static dyn NetDevice) {
    DEVICES.lock().push(dev);
    // Registered after the network stack started (a USB adapter): attach it now.
    crate::net::device_added(dev);
}

use vibe_abi::net as nabi;

/// `nabi::PREFER_*`; `u8::MAX` until first read (then from the `netdev=` boot argument).
static PREFER: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(u8::MAX);

/// Which device carries the network (`nabi::PREFER_*`). The boot argument `netdev=` sets the
/// starting value: `wlan0` or `wifi` WiFi, `eth0` or `wired` wired; `CONFIG_PREFER` changes it.
pub fn prefer() -> u32 {
    use core::sync::atomic::Ordering;
    let p = PREFER.load(Ordering::Acquire);
    if p != u8::MAX {
        return p as u32;
    }
    let v = match crate::bootargs::value("netdev") {
        Some("wlan0" | "wifi") => nabi::PREFER_WIFI,
        Some("eth0" | "wired") => nabi::PREFER_WIRED,
        _ => nabi::PREFER_AUTO,
    };
    let _ = PREFER.compare_exchange(u8::MAX, v as u8, Ordering::AcqRel, Ordering::Acquire);
    PREFER.load(Ordering::Acquire) as u32
}

pub fn set_prefer(p: u32) {
    PREFER.store(p as u8, core::sync::atomic::Ordering::Release);
}

/// Every registered network device.
pub fn list() -> Vec<&'static dyn NetDevice> {
    DEVICES.lock().clone()
}

/// Whether `d` may be the interface under the preference.
pub fn allowed(d: &dyn NetDevice) -> bool {
    match prefer() {
        nabi::PREFER_WIRED => !d.wireless(),
        // With the radio switched off the cable may carry the network: switching WiFi off
        // must not leave a plugged-in machine offline.
        nabi::PREFER_WIFI => d.wireless() || wifi_off(),
        _ => true,
    }
}

/// The WiFi radio exists and is switched off.
fn wifi_off() -> bool {
    crate::drivers::wifi::get().is_some_and(|w| w.is_off())
}

/// The first network device allowed, if any.
pub fn first() -> Option<&'static dyn NetDevice> {
    DEVICES.lock().iter().copied().find(|d| allowed(*d))
}

/// The device the interface should be on: the first allowed one with a link, wired before
/// WiFi; `None` when no allowed device has a link.
pub fn preferred() -> Option<&'static dyn NetDevice> {
    let devs = DEVICES.lock();
    let up = |wireless: bool| {
        devs.iter()
            .copied()
            .find(|d| d.wireless() == wireless && allowed(*d) && d.link_up())
    };
    up(false).or_else(|| up(true))
}

/// `nabi::FLAG_WIRED_*` / `FLAG_WIFI_*`: every device's presence and link, and whether the
/// WiFi radio is switched off.
pub fn summary() -> u32 {
    let mut f = 0;
    for d in DEVICES.lock().iter() {
        let (present, link) = if d.wireless() {
            (nabi::FLAG_WIFI_PRESENT, nabi::FLAG_WIFI_LINK)
        } else {
            (nabi::FLAG_WIRED_PRESENT, nabi::FLAG_WIRED_LINK)
        };
        f |= present;
        if d.link_up() {
            f |= link;
        }
    }
    if wifi_off() {
        f |= nabi::FLAG_WIFI_PRESENT | nabi::FLAG_WIFI_OFF;
    }
    f
}

/// The machine has wired and wireless devices (the preference means something).
pub fn has_choice() -> bool {
    let devs = DEVICES.lock();
    devs.iter().any(|d| d.wireless()) && devs.iter().any(|d| !d.wireless())
}

/// Called by drivers (IRQ context) when there is work for the network thread.
pub fn wake() {
    crate::net::kick();
}
