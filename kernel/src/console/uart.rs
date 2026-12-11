//! The console's UART: one of the kinds the console drives, chosen from the device tree, with
//! static dispatch. What the console's transmit path needs from each kind differs (see the
//! module documentation of `console`): the PL011 takes a burst into an empty FIFO and has a
//! latched transmit interrupt the console unmasks to wake its drain thread; the Amlogic UART
//! takes bytes while its FIFO is not full and has no latch (the console pends its interrupt
//! at the interrupt controller instead). The kind-specific parts of the transmit path are in
//! `console` (`write_async`, `Console::kick`, `tx_irq`); the rest is here.
//!
//! Adding a kind (a 16550 / DW-APB for Allwinner boards, say): a module with its registers, a
//! variant in [`Kind`] and [`Uart`], its compatible strings in [`Kind::of`], an arm in each
//! `match` below and in those three places in `console`.

use crate::dtb::Node;
use crate::mm::mmio::MmioRegion;

use super::meson::{self, Meson};
use super::pl011::{self, Pl011};

/// Longest burst any kind takes off the ring at once (the buffers' size).
pub const BURST_MAX: usize = max(pl011::FIFO_DEPTH, meson::FIFO_DEPTH);

const fn max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    /// ARM PL011 (QEMU `virt`, Raspberry Pi).
    Pl011 = 1,
    /// Amlogic Meson UART (Banana Pi BPI-M5).
    Meson = 2,
}

impl Kind {
    /// The kind of UART `node` is, if the console drives it.
    pub fn of(node: &Node) -> Option<Kind> {
        if node.is_compatible("arm,pl011") {
            Some(Kind::Pl011)
        } else if node.is_compatible("amlogic,meson-ao-uart")
            || node.is_compatible("amlogic,meson-gx-uart")
        {
            Some(Kind::Meson)
        } else {
            None
        }
    }

    fn from_u8(v: u8) -> Option<Kind> {
        match v {
            1 => Some(Kind::Pl011),
            2 => Some(Kind::Meson),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Uart {
    Pl011(Pl011),
    Meson(Meson),
}

impl Uart {
    pub fn new(kind: Kind, regs: MmioRegion) -> Self {
        match kind {
            Kind::Pl011 => Uart::Pl011(Pl011::new(regs)),
            Kind::Meson => Uart::Meson(Meson::new(regs)),
        }
    }

    /// For the panic path: `kind` as stored by [`Uart::kind`] `as u8`.
    pub fn from_raw_kind(kind: u8, regs: MmioRegion) -> Option<Self> {
        Kind::from_u8(kind).map(|k| Uart::new(k, regs))
    }

    pub fn kind(&self) -> Kind {
        match self {
            Uart::Pl011(_) => Kind::Pl011,
            Uart::Meson(_) => Kind::Meson,
        }
    }

    /// Takes the UART over (once, when the console attaches it); returns its interrupt-enable
    /// register as now in force (PL011 IMSC, Meson CONTROL), the console's copy.
    pub fn attach(&self) -> u32 {
        match self {
            Uart::Pl011(u) => {
                u.init();
                u.imsc()
            }
            Uart::Meson(u) => u.attach(),
        }
    }

    /// How many bytes a burst taken off the ring holds at most.
    pub fn burst(&self) -> usize {
        match self {
            Uart::Pl011(_) => pl011::FIFO_DEPTH,
            Uart::Meson(_) => meson::FIFO_DEPTH,
        }
    }

    /// Writes a claimed burst, polling for FIFO room (early boot, a flush, an overflowing line,
    /// the self-tests; QEMU's FIFO is never busy). The caller then releases the transmitter or
    /// goes on with it.
    pub fn write_polled(&self, b: &[u8]) {
        match self {
            Uart::Pl011(u) => {
                while !u.tx_empty() {
                    core::hint::spin_loop();
                }
                u.write_fifo(b);
            }
            Uart::Meson(u) => {
                u.write_polled(b);
            }
        }
    }

    /// Panic path: writes `s` (LF -> CRLF), polling, owning nothing.
    pub fn write_bytes(&self, s: &[u8]) {
        match self {
            Uart::Pl011(u) => u.write_bytes(s),
            Uart::Meson(u) => u.write_bytes(s),
        }
    }

    /// Enables reception and its interrupt; `en` is the console's copy of the interrupt-enable
    /// register, the new value is returned.
    pub fn enable_rx(&self, en: u32) -> u32 {
        match self {
            Uart::Pl011(u) => u.enable_rx(en),
            Uart::Meson(u) => {
                let en = en | meson::CTRL_RX_INT_EN;
                u.set_control(en);
                en
            }
        }
    }
}
