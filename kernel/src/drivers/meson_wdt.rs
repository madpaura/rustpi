//! The Amlogic GXBB/G12/SM1 SoC watchdog (`amlogic,meson-gxbb-wdt`; on the BPI-M5 / M2 Pro at
//! 0xFFD0_F0D0 behind the device tree's bus translation). Used only when the `wdt=` boot option
//! asks for it (`crate::stall`, which services it while every CPU is alive); without the option
//! the kernel never touches it (U-Boot may have armed it: its count then runs on).
//!
//! Registers (Linux `drivers/watchdog/meson_gxbb_wdt.c`; the bench script `m5.ps1` arms the same
//! ones from U-Boot): CTRL at +0 (bit 18 enable, bit 21 system reset on expiry, bits 24/25 the
//! clock and its divider on, bits 17:0 the divider: input clock / 1000 makes the count tick in
//! milliseconds), TCNT at +8 (bits 15:0 the expiry count, bits 31:16 read the running count),
//! RSET at +0xC (any write restarts the count: the service). So the longest timeout is 65.535 s.
//! The input clock is the node's `clocks` (the 24 MHz crystal, a `fixed-clock`): its
//! `clock-frequency` is read, never assumed.

use alloc::format;
use alloc::string::String;

use vibe_fdt::Fdt;

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;

pub const COMPATIBLE: &str = "amlogic,meson-gxbb-wdt";

pub const CTRL: usize = 0x0;
pub const TCNT: usize = 0x8;
pub const RSET: usize = 0xC;
pub const SPAN: u64 = 0x10;

pub const CTRL_EN: u32 = 1 << 18;
pub const CTRL_SYS_RESET: u32 = 1 << 21;
pub const CTRL_CLK_EN: u32 = 1 << 24;
pub const CTRL_CLKDIV_EN: u32 = 1 << 25;
pub const CTRL_DIV_MASK: u32 = (1 << 18) - 1;
pub const TCNT_MAX: u32 = 0xFFFF;

/// Register access (the hardware, or simulated registers in the self-tests).
pub trait Regs {
    fn read(&mut self, off: usize) -> u32;
    fn write(&mut self, off: usize, v: u32);
}

impl Regs for MmioRegion {
    fn read(&mut self, off: usize) -> u32 {
        self.read32(off)
    }

    fn write(&mut self, off: usize, v: u32) {
        self.write32(off, v)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WdtError {
    /// The input clock does not divide to a millisecond tick in 18 bits.
    Clock(u32),
    /// A timeout of 0 or above 65 535 ms.
    Timeout(u32),
    /// CTRL did not read back as written (the value read).
    Stuck(u32),
}

/// CTRL as armed: reset on expiry, clock and divider on, a millisecond tick, enabled.
pub fn ctrl_word(clk_hz: u32) -> Result<u32, WdtError> {
    let div = clk_hz / 1000;
    if clk_hz == 0 || !clk_hz.is_multiple_of(1000) || div == 0 || div > CTRL_DIV_MASK {
        return Err(WdtError::Clock(clk_hz));
    }
    Ok(CTRL_SYS_RESET | CTRL_CLK_EN | CTRL_CLKDIV_EN | CTRL_EN | div)
}

/// Arms the watchdog for `ms` milliseconds from now: the count restarted first (an earlier
/// arming, U-Boot's, keeps running meanwhile and cannot expire in between), then the expiry,
/// then CTRL whole (the divider and the reset bit as needed, enabled). Returns CTRL as read
/// back.
pub fn arm(r: &mut dyn Regs, clk_hz: u32, ms: u32) -> Result<u32, WdtError> {
    let ctrl = ctrl_word(clk_hz)?;
    if ms == 0 || ms > TCNT_MAX {
        return Err(WdtError::Timeout(ms));
    }
    r.write(RSET, 0);
    r.write(TCNT, ms);
    r.write(CTRL, ctrl);
    r.write(RSET, 0);
    let back = r.read(CTRL);
    if back & (ctrl | CTRL_DIV_MASK) != ctrl {
        return Err(WdtError::Stuck(back));
    }
    Ok(back)
}

/// The service: the count starts again from zero.
#[inline]
pub fn feed(r: &mut dyn Regs) {
    r.write(RSET, 0);
}

/// The watchdog's node: `(register base, clock in Hz)`, `Ok(None)` when the tree has none.
pub fn find(fdt: &Fdt<'_>) -> Result<Option<(u64, u32)>, String> {
    let Some(node) = fdt.find_available(COMPATIBLE).next() else {
        return Ok(None);
    };
    let (pa, len) = fdt
        .translate_reg(&node)
        .next()
        .ok_or("no translatable reg")?;
    if len < SPAN {
        return Err(format!("reg {:#x} bytes, {:#x} needed", len, SPAN));
    }
    let clk = node
        .prop_u32("clocks")
        .and_then(|ph| fdt.find_phandle(ph))
        .ok_or("no clocks phandle")?;
    if !clk.is_compatible("fixed-clock") {
        return Err(format!(
            "clock {} is not a fixed-clock: its rate is unknown",
            clk.name()
        ));
    }
    let hz = clk
        .prop_u32("clock-frequency")
        .ok_or("the clock has no clock-frequency")?;
    Ok(Some((pa, hz)))
}

struct Wdt {
    regs: MmioRegion,
    pa: u64,
    clk_hz: u32,
}

static WDT: Once<Wdt> = Once::new();

/// Maps the watchdog and arms it for `ms`. `Ok(None)`: this machine has none.
pub fn start(ms: u32) -> Result<Option<(u64, u32)>, String> {
    let Some((pa, hz)) = find(crate::dtb::get())? else {
        return Ok(None);
    };
    let mut regs = mm::ioremap(pa as usize, SPAN as usize)
        .map_err(|e| format!("cannot map {:#x}: {:?}", pa, e))?;
    let back = arm(&mut regs, hz, ms).map_err(|e| format!("{:?}", e))?;
    let _ = WDT.set(Wdt {
        regs,
        pa,
        clk_hz: hz,
    });
    Ok(Some((pa, back)))
}

/// Whether [`start`] armed the hardware.
pub fn armed() -> bool {
    WDT.get().is_some()
}

/// Services the watchdog (any CPU, any context: one register write).
#[inline]
pub fn service() {
    if let Some(w) = WDT.get() {
        let mut r = w.regs;
        feed(&mut r);
    }
}

/// The count so far in milliseconds (TCNT's upper half), for the stall report.
pub fn count_ms() -> Option<u32> {
    WDT.get().map(|w| w.regs.read32(TCNT) >> 16)
}

/// The armed watchdog's address and clock (for the log).
pub fn describe() -> Option<(u64, u32)> {
    WDT.get().map(|w| (w.pa, w.clk_hz))
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use vibe_fdt::tree::{Tree, cells, reg};

    /// Simulated registers: what was written, in order; CTRL reads back what was written.
    struct Sim {
        ctrl: u32,
        ops: Vec<(usize, u32)>,
        stuck: bool,
    }

    impl Regs for Sim {
        fn read(&mut self, off: usize) -> u32 {
            if off == CTRL { self.ctrl } else { 0 }
        }

        fn write(&mut self, off: usize, v: u32) {
            self.ops.push((off, v));
            if off == CTRL && !self.stuck {
                self.ctrl = v;
            }
        }
    }

    crate::ktest!(
        fn meson_wdt_arm_sequence_and_words() {
            // U-Boot's arming from the bench script, 24 MHz: 0x0324_5DC0.
            assert_eq!(ctrl_word(24_000_000), Ok(0x0324_5DC0));
            let mut s = Sim {
                ctrl: 0x0324_5DC0,
                ops: Vec::new(),
                stuck: false,
            };
            assert_eq!(arm(&mut s, 24_000_000, 10_000), Ok(0x0324_5DC0));
            assert_eq!(
                s.ops,
                [(RSET, 0), (TCNT, 10_000), (CTRL, 0x0324_5DC0), (RSET, 0)]
            );
            s.ops.clear();
            feed(&mut s);
            assert_eq!(s.ops, [(RSET, 0)]);
            // Refusals: no tick in milliseconds, a timeout the count cannot hold, a CTRL that
            // does not take the write.
            assert_eq!(ctrl_word(32_768), Err(WdtError::Clock(32_768)));
            assert_eq!(ctrl_word(0), Err(WdtError::Clock(0)));
            assert_eq!(
                ctrl_word(1_000_000_000),
                Err(WdtError::Clock(1_000_000_000))
            );
            assert_eq!(arm(&mut s, 24_000_000, 0), Err(WdtError::Timeout(0)));
            assert_eq!(
                arm(&mut s, 24_000_000, 65_536),
                Err(WdtError::Timeout(65_536))
            );
            let mut st = Sim {
                ctrl: 0,
                ops: Vec::new(),
                stuck: true,
            };
            assert_eq!(arm(&mut st, 24_000_000, 5000), Err(WdtError::Stuck(0)));
        }
    );

    fn tree(clock_compatible: &str, hz: Option<u32>) -> Vec<u8> {
        let mut t = Tree::new();
        let x = t.ensure("/xtal-clk");
        x.set_str("compatible", clock_compatible);
        x.set_u32("phandle", 7);
        if let Some(hz) = hz {
            x.set_u32("clock-frequency", hz);
        }
        let soc = t.ensure("/soc");
        soc.set_str("compatible", "simple-bus");
        soc.set_u32("#address-cells", 2);
        soc.set_u32("#size-cells", 2);
        soc.set_prop("ranges", &[]);
        let bus = t.ensure("/soc/bus@ffd00000");
        bus.set_str("compatible", "simple-bus");
        bus.set_u32("#address-cells", 2);
        bus.set_u32("#size-cells", 2);
        // Child 0 is the parent's 0xFFD0_0000 (U-Boot's tree: the CBUS block).
        bus.set_prop("ranges", &cells(&[0, 0, 0, 0xffd0_0000, 0, 0x25000]));
        let w = t.ensure("/soc/bus@ffd00000/watchdog@f0d0");
        w.set_str("compatible", COMPATIBLE);
        w.set_prop("reg", &reg(2, 2, &[(0xf0d0, 0x10)]));
        w.set_u32("clocks", 7);
        t.to_blob()
    }

    crate::ktest!(
        fn meson_wdt_found_in_the_tree() {
            let blob = tree("fixed-clock", Some(24_000_000));
            let f = Fdt::new(&blob).unwrap();
            assert_eq!(find(&f), Ok(Some((0xFFD0_F0D0, 24_000_000))));
            let blob = tree("amlogic,g12a-clkc", Some(24_000_000));
            assert!(find(&Fdt::new(&blob).unwrap()).is_err());
            let blob = tree("fixed-clock", None);
            assert!(find(&Fdt::new(&blob).unwrap()).is_err());
            let empty = Tree::new().to_blob();
            assert_eq!(find(&Fdt::new(&empty).unwrap()), Ok(None));
        }
    );
}
