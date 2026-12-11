//! Output pins of the Amlogic G12A/SM1 peripherals pin controller
//! (`amlogic,meson-g12a-periphs-pinctrl`, its `gpio-controller` bank node at 0xFF63_4440 on the
//! Banana Pi BPI-M5): mux to GPIO, direction, value, read back.
//!
//! Pins come from the device tree as it expresses them, never by number alone: a `gpio-hog`
//! child of the controller (`gpios = <pin flags>`, `output-high`/`output-low`) or a
//! `regulator-fixed` with a `gpio`/`gpios` property (`<&controller pin flags>`) named by a
//! consumer's `phy-supply`. Specifiers are parsed with the controller's `#gpio-cells` (2: pin,
//! flags); flag bit 0 is active-low, any other flag is refused. For a fixed regulator the
//! polarity is `enable-active-high` alone (absent: active low), as Linux's gpiolib quirk for
//! that binding has it.
//!
//! # Register layout (`docs/bpi-m5-usb.md` section 3.2)
//!
//! The bank node's `reg` regions are named `gpio`, `pull`, `pull-enable`, `mux`, `ds`. For a pin
//! of a bank: register = region + reg * 4, bit = (pin - bank's first pin) * stride (stride 1;
//! 4 for the mux nibble). Mux nibble 0 = GPIO; direction bit 0 = output, 1 = input; output bit 1
//! = high; input bit = the pad's level. An output is set up as Linux does: mux nibble 0, the
//! output value, then the direction. Pull and drive strength are left alone (Linux sets no bias
//! for these lines).
//!
//! Only bank H's register facts are in the USB fact sheet, and of it only GPIOH_0..GPIOH_7 (the
//! mux nibble of GPIOH_8 would be the next register's); bank Z (GPIOZ_0..15, the Ethernet's) is
//! from `docs/bpi-m5-net-mmc.md` A.3. Every other pin and bank is refused rather than guessed.
//! The AO pin controller is not supported at all. A [`ResetLine`] may be open drain
//! (`snps,reset-gpio`): released to an input instead of driven high.

use core::fmt;

use vibe_fdt::{Fdt, Node};

use crate::drivers::meson_usb::{Io, SpecError, phandle_args, update};

pub const PINCTRL_COMPATIBLE: &str = "amlogic,meson-g12a-periphs-pinctrl";
/// `GPIO_ACTIVE_LOW` (`dt-bindings/gpio/gpio.h`); the only flag accepted.
const GPIO_ACTIVE_LOW: u32 = 1;
/// Longest `startup-delay-us` honoured (a larger value is taken as this).
const MAX_STARTUP_US: u32 = 1_000_000;

/// One bank's register facts (Linux `pinctrl-meson-g12a.c`).
struct Bank {
    prefix: &'static str,
    first: u32,
    count: u32,
    dir_reg: u64,
    out_reg: u64,
    in_reg: u64,
    bit: u32,
    mux_reg: u64,
    mux_offset: u32,
}

/// GPIOH_0 = pin 16 (`dt-bindings/gpio/meson-g12a-gpio.h`): dir reg 9, out 10, in 11, bit 0;
/// mux register 0xB, offset 0. GPIOH_8 is left out (see the module docs).
/// GPIOZ_0 = pin 0 (`docs/bpi-m5-net-mmc.md` A.3): dir reg 12, out 13, in 14, bit 0; mux
/// register 6, offset 0, GPIOZ_8..15 in the next mux register.
const BANKS: &[Bank] = &[
    Bank {
        prefix: "GPIOH_",
        first: 16,
        count: 8,
        dir_reg: 9,
        out_reg: 10,
        in_reg: 11,
        bit: 0,
        mux_reg: 0xB,
        mux_offset: 0,
    },
    Bank {
        prefix: "GPIOZ_",
        first: 0,
        count: 16,
        dir_reg: 12,
        out_reg: 13,
        in_reg: 14,
        bit: 0,
        mux_reg: 6,
        mux_offset: 0,
    },
];

/// A pin's registers, by physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinRegs {
    pub pin: u32,
    pub mux: u64,
    pub mux_shift: u32,
    pub dir: u64,
    pub out: u64,
    pub input: u64,
    /// The pin's bit in `dir`, `out` and `input`.
    pub mask: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpioError {
    /// The specifier's phandle or cells are unusable.
    Spec(SpecError),
    /// The node named is not a `gpio-controller`.
    NotAController,
    /// Not an available bank of the peripherals pin controller, or not a `regulator-fixed`.
    Unsupported,
    /// The controller's `#gpio-cells` is not 2, or the specifier's cell count differs.
    BadCells(usize),
    /// Flags other than active-low.
    Flags(u32),
    /// No register facts for this pin.
    NoFacts(u32),
    /// The controller's `gpio-ranges` do not map this line 1:1 to its pin.
    Ranges(u32),
    /// The bank node's `reg`/`reg-names` lack the `gpio` or `mux` region, or are too small.
    NoReg,
    /// A hog that is not an output.
    HogNotOutput,
    /// A hog for more than one line.
    HogLines,
    /// The regulator's own supply needs switching too (not supported).
    Upstream,
}

/// The registers of `pin`, given the bank node's `gpio` and `mux` regions `(address, size)`.
pub fn pin_regs(gpio: (u64, u64), mux: (u64, u64), pin: u32) -> Result<PinRegs, GpioError> {
    let b = BANKS
        .iter()
        .find(|b| pin >= b.first && pin - b.first < b.count)
        .ok_or(GpioError::NoFacts(pin))?;
    let i = pin - b.first;
    let last = b.dir_reg.max(b.out_reg).max(b.in_reg);
    // A nibble past bit 31 is in the next mux register.
    let shift = b.mux_offset + 4 * i;
    let mux_reg = b.mux_reg + (shift / 32) as u64;
    if 4 * last + 4 > gpio.1 || 4 * mux_reg + 4 > mux.1 {
        return Err(GpioError::NoReg);
    }
    Ok(PinRegs {
        pin,
        mux: mux.0 + 4 * mux_reg,
        mux_shift: shift % 32,
        dir: gpio.0 + 4 * b.dir_reg,
        out: gpio.0 + 4 * b.out_reg,
        input: gpio.0 + 4 * b.in_reg,
        mask: 1 << (b.bit + i),
    })
}

/// A pin's name for the log: `GPIOH_4`.
pub struct PinName(pub u32);

impl fmt::Display for PinName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match BANKS
            .iter()
            .find(|b| self.0 >= b.first && self.0 - b.first < b.count)
        {
            Some(b) => write!(f, "{}{}", b.prefix, self.0 - b.first),
            None => write!(f, "pin {}", self.0),
        }
    }
}

/// An output pin: its registers and polarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Output {
    pub regs: PinRegs,
    pub active_low: bool,
    /// The bank's `gpio` and `mux` regions `(address, size)`.
    pub windows: [(u64, u64); 2],
}

/// A pin as read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinState {
    pub mux: u32,
    pub output: bool,
    pub out_high: bool,
    pub level_high: bool,
}

impl fmt::Display for PinState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hl = |b: bool| if b { "high" } else { "low" };
        write!(
            f,
            "read back: mux {}{}, {}, output latch {}, pad {}",
            self.mux,
            if self.mux == 0 {
                " (GPIO)"
            } else {
                " (NOT GPIO)"
            },
            if self.output { "output" } else { "INPUT" },
            hl(self.out_high),
            hl(self.level_high)
        )
    }
}

impl Output {
    fn physical(&self, active: bool) -> u32 {
        if active ^ self.active_low {
            self.regs.mask
        } else {
            0
        }
    }

    /// Makes the pin a GPIO output driving `active` (logical): mux, value, then direction.
    pub fn configure(&self, io: &mut dyn Io, active: bool) {
        let r = &self.regs;
        update(io, r.mux, 0xF << r.mux_shift, 0);
        update(io, r.out, r.mask, self.physical(active));
        update(io, r.dir, r.mask, 0);
    }

    /// Drives `active` (logical) on a pin already configured.
    pub fn set(&self, io: &mut dyn Io, active: bool) {
        update(io, self.regs.out, self.regs.mask, self.physical(active));
    }

    pub fn read_back(&self, io: &mut dyn Io) -> PinState {
        let r = &self.regs;
        PinState {
            mux: (io.read(r.mux) >> r.mux_shift) & 0xF,
            output: io.read(r.dir) & r.mask == 0,
            out_high: io.read(r.out) & r.mask != 0,
            level_high: io.read(r.input) & r.mask != 0,
        }
    }
}

fn cell(v: &[u8], i: usize) -> Option<u32> {
    let b = v.get(4 * i..4 * i + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// The bank node's `gpio` and `mux` regions.
fn regions<'a>(fdt: &'a Fdt<'a>, ctrl: &Node<'a>) -> Result<[(u64, u64); 2], GpioError> {
    let mut gpio = None;
    let mut mux = None;
    if fdt.translate_reg(ctrl).count() != ctrl.reg().count() {
        return Err(GpioError::NoReg);
    }
    for (name, r) in ctrl.prop_strs("reg-names").zip(fdt.translate_reg(ctrl)) {
        match name {
            "gpio" => gpio = Some(r),
            "mux" => mux = Some(r),
            _ => {}
        }
    }
    Ok([gpio.ok_or(GpioError::NoReg)?, mux.ok_or(GpioError::NoReg)?])
}

/// With `gpio-ranges`, the controller's line `pin` must be pin `pin` of the pin controller.
fn check_ranges(ctrl: &Node<'_>, pin: u32) -> Result<(), GpioError> {
    let Some(v) = ctrl.prop("gpio-ranges") else {
        return Ok(());
    };
    // <&pinctrl gpio-base pin-base count>, each 4 cells.
    let mut i = 0;
    while let (Some(gpio_base), Some(pin_base), Some(count)) =
        (cell(v, i + 1), cell(v, i + 2), cell(v, i + 3))
    {
        if pin >= gpio_base && pin - gpio_base < count {
            return if gpio_base == pin_base {
                Ok(())
            } else {
                Err(GpioError::Ranges(pin))
            };
        }
        i += 4;
    }
    Err(GpioError::Ranges(pin))
}

/// The output `cells` (pin, flags) name on controller `ctrl`.
pub fn output<'a>(fdt: &'a Fdt<'a>, ctrl: &Node<'a>, cells: &[u32]) -> Result<Output, GpioError> {
    output_with(fdt, ctrl, cells, GPIO_ACTIVE_LOW)
}

/// [`output`], accepting the flags in `allowed` as well.
fn output_with<'a>(
    fdt: &'a Fdt<'a>,
    ctrl: &Node<'a>,
    cells: &[u32],
    allowed: u32,
) -> Result<Output, GpioError> {
    if ctrl.prop("gpio-controller").is_none() {
        return Err(GpioError::NotAController);
    }
    let supported = fdt
        .parent_of(ctrl)
        .is_some_and(|p| p.is_compatible(PINCTRL_COMPATIBLE));
    if !supported || !fdt.is_available(ctrl) {
        return Err(GpioError::Unsupported);
    }
    let n = ctrl.prop_u32("#gpio-cells").unwrap_or(0) as usize;
    let &[pin, flags] = cells else {
        return Err(GpioError::BadCells(cells.len()));
    };
    if n != 2 {
        return Err(GpioError::BadCells(n));
    }
    if flags & !allowed != 0 {
        return Err(GpioError::Flags(flags));
    }
    check_ranges(ctrl, pin)?;
    let windows = regions(fdt, ctrl)?;
    Ok(Output {
        regs: pin_regs(windows[0], windows[1], pin)?,
        active_low: flags & GPIO_ACTIVE_LOW != 0,
        windows,
    })
}

/// `GPIO_SINGLE_ENDED | GPIO_LINE_OPEN_DRAIN` (`dt-bindings/gpio/gpio.h`).
pub const GPIO_OPEN_DRAIN: u32 = 6;

/// A reset line that may be open drain (`snps,reset-gpio = <&gpio GPIOZ_15 (GPIO_ACTIVE_LOW |
/// GPIO_OPEN_DRAIN)>`, the Ethernet PHY's on the BPI-M5): an open-drain line is never driven
/// high, it is released to an input and the board's pull-up takes it there.
#[derive(Clone, Copy, Debug)]
pub struct ResetLine {
    pub out: Output,
    pub open_drain: bool,
}

/// The reset line `consumer`'s `prop` names, if the property is there.
pub fn reset_line<'a>(
    fdt: &'a Fdt<'a>,
    consumer: &Node<'a>,
    prop: &str,
) -> Result<Option<ResetLine>, GpioError> {
    if consumer.prop(prop).is_none() {
        return Ok(None);
    }
    let spec = phandle_args(fdt, consumer, prop, "#gpio-cells", 0).map_err(GpioError::Spec)?;
    let flags = spec.cells().get(1).copied().unwrap_or(0);
    let out = output_with(
        fdt,
        &spec.node,
        spec.cells(),
        GPIO_ACTIVE_LOW | GPIO_OPEN_DRAIN,
    )?;
    Ok(Some(ResetLine {
        out,
        open_drain: flags & GPIO_OPEN_DRAIN == GPIO_OPEN_DRAIN,
    }))
}

impl ResetLine {
    /// Muxes the pin to GPIO (its level untouched until [`ResetLine::set`]).
    pub fn take(&self, io: &mut dyn Io) {
        let r = &self.out.regs;
        update(io, r.mux, 0xF << r.mux_shift, 0);
    }

    /// Puts the line in its `active` (logical) state: low is always driven; high is driven on
    /// a push-pull line and released (direction input) on an open-drain one.
    pub fn set(&self, io: &mut dyn Io, active: bool) {
        let r = &self.out.regs;
        let high = active ^ self.out.active_low;
        if self.open_drain && high {
            update(io, r.dir, 0, r.mask);
        } else {
            update(io, r.out, r.mask, if high { r.mask } else { 0 });
            update(io, r.dir, r.mask, 0);
        }
    }

    /// Drives the line high whatever its kind (the fallback when a released open-drain line
    /// reads low: no pull-up on the board).
    pub fn drive_high(&self, io: &mut dyn Io) {
        let r = &self.out.regs;
        update(io, r.out, 0, r.mask);
        update(io, r.dir, r.mask, 0);
    }
}

/// A switched supply: a `regulator-fixed` on a GPIO.
#[derive(Clone, Copy, Debug)]
pub struct Supply<'a> {
    pub name: &'a str,
    pub out: Output,
    pub startup_us: u32,
}

fn regulator_gpio_prop(n: &Node<'_>) -> Option<&'static str> {
    ["gpios", "gpio"].into_iter().find(|p| n.prop(p).is_some())
}

/// The supply `consumer`'s `phy-supply` names, when a GPIO switches it. `None` without a
/// `phy-supply`, or for a fixed regulator without a GPIO (always on).
pub fn phy_supply<'a>(
    fdt: &'a Fdt<'a>,
    consumer: &Node<'a>,
) -> Result<Option<Supply<'a>>, GpioError> {
    let Some(ph) = consumer.prop_u32("phy-supply") else {
        return Ok(None);
    };
    let reg = fdt
        .find_phandle(ph)
        .ok_or(GpioError::Spec(SpecError::UnknownPhandle(ph)))?;
    if !reg.is_compatible("regulator-fixed") || !fdt.is_available(&reg) {
        return Err(GpioError::Unsupported);
    }
    // Its own supplies: switching one of those needs facts this driver does not have.
    let mut up = reg.prop_u32("vin-supply");
    for _ in 0..4 {
        let Some(ph) = up else { break };
        let n = fdt
            .find_phandle(ph)
            .ok_or(GpioError::Spec(SpecError::UnknownPhandle(ph)))?;
        if regulator_gpio_prop(&n).is_some() {
            return Err(GpioError::Upstream);
        }
        up = n.prop_u32("vin-supply");
    }
    let Some(prop) = regulator_gpio_prop(&reg) else {
        return Ok(None);
    };
    let spec = phandle_args(fdt, &reg, prop, "#gpio-cells", 0).map_err(GpioError::Spec)?;
    let mut out = output(fdt, &spec.node, spec.cells())?;
    out.active_low = reg.prop("enable-active-high").is_none();
    Ok(Some(Supply {
        name: reg.prop_str("regulator-name").unwrap_or(reg.name()),
        out,
        startup_us: reg
            .prop_u32("startup-delay-us")
            .unwrap_or(0)
            .min(MAX_STARTUP_US),
    }))
}

/// A `gpio-hog` output line.
#[derive(Clone, Copy, Debug)]
pub struct Hog<'a> {
    pub name: &'a str,
    pub out: Output,
    /// The value the hog asks for (logical: `output-high` = true).
    pub value: bool,
}

/// The first `gpio-hog` whose `line-name` or node name (without unit address) is in `names`.
pub fn find_hog<'a>(fdt: &'a Fdt<'a>, names: &[&str]) -> Result<Option<Hog<'a>>, GpioError> {
    let Some(n) = fdt.nodes().find(|n| {
        n.prop("gpio-hog").is_some()
            && (n.prop_str("line-name").is_some_and(|l| names.contains(&l))
                || names.contains(&n.name().split('@').next().unwrap_or("")))
    }) else {
        return Ok(None);
    };
    let ctrl = fdt.parent_of(&n).ok_or(GpioError::NotAController)?;
    let k = ctrl.prop_u32("#gpio-cells").unwrap_or(0) as usize;
    if k == 0 || k > 4 {
        return Err(GpioError::BadCells(k));
    }
    let raw = n.prop("gpios").ok_or(GpioError::Spec(SpecError::Missing))?;
    if raw.len() != 4 * k {
        return Err(GpioError::HogLines);
    }
    let mut cells = [0u32; 4];
    for (i, c) in cells.iter_mut().enumerate().take(k) {
        *c = cell(raw, i).ok_or(GpioError::Spec(SpecError::Truncated))?;
    }
    let value = if n.prop("output-high").is_some() {
        true
    } else if n.prop("output-low").is_some() {
        false
    } else {
        return Err(GpioError::HogNotOutput);
    };
    Ok(Some(Hog {
        name: n.prop_str("line-name").unwrap_or(n.name()),
        out: output(fdt, &ctrl, &cells[..k])?,
        value,
    }))
}

#[cfg(feature = "selftest")]
mod tests {
    use super::*;
    use crate::drivers::meson_usb::testing::{Op, PH_GPIO, PH_GPIO_AO, Recorder, m5_tree};
    use vibe_fdt::tree::{Tree, cells};

    const GPIO: (u64, u64) = (0xFF63_4440, 0x4C);
    const MUX: (u64, u64) = (0xFF63_46C0, 0x40);

    crate::ktest!(
        fn meson_gpio_pin_to_register_and_bit() {
            let h4 = pin_regs(GPIO, MUX, 20).unwrap();
            assert_eq!(
                (h4.mux, h4.mux_shift, h4.dir, h4.out, h4.input, h4.mask),
                (
                    0xFF63_46EC,
                    16,
                    0xFF63_4464,
                    0xFF63_4468,
                    0xFF63_446C,
                    1 << 4
                )
            );
            let h6 = pin_regs(GPIO, MUX, 22).unwrap();
            assert_eq!(
                (h6.mux, h6.mux_shift, h6.dir, h6.out, h6.input, h6.mask),
                (
                    0xFF63_46EC,
                    24,
                    0xFF63_4464,
                    0xFF63_4468,
                    0xFF63_446C,
                    1 << 6
                )
            );
            let h0 = pin_regs(GPIO, MUX, 16).unwrap();
            assert_eq!((h0.mux_shift, h0.mask), (0, 1));
            let h7 = pin_regs(GPIO, MUX, 23).unwrap();
            assert_eq!((h7.mux_shift, h7.mask), (28, 1 << 7));
            // No facts: GPIOH_8 (24), the banks after H.
            for pin in [24, 25, 85, 86, u32::MAX] {
                assert_eq!(pin_regs(GPIO, MUX, pin), Err(GpioError::NoFacts(pin)));
            }
            // Bank Z (net-mmc fact sheet A.3): GPIOZ_14 and GPIOZ_15 in the second mux register.
            let z15 = pin_regs(GPIO, MUX, 15).unwrap();
            assert_eq!(
                (z15.mux, z15.mux_shift, z15.dir, z15.out, z15.input, z15.mask),
                (
                    0xFF63_46DC,
                    28,
                    0xFF63_4470,
                    0xFF63_4474,
                    0xFF63_4478,
                    1 << 15
                )
            );
            let z14 = pin_regs(GPIO, MUX, 14).unwrap();
            assert_eq!((z14.mux, z14.mux_shift), (0xFF63_46DC, 24));
            let z0 = pin_regs(GPIO, MUX, 0).unwrap();
            assert_eq!((z0.mux, z0.mux_shift, z0.mask), (0xFF63_46D8, 0, 1));
            assert_eq!(alloc::format!("{}", PinName(15)), "GPIOZ_15");
            // Regions too small for the registers.
            assert_eq!(pin_regs((GPIO.0, 0x2C), MUX, 20), Err(GpioError::NoReg));
            assert_eq!(pin_regs(GPIO, (MUX.0, 0x2C), 20), Err(GpioError::NoReg));
            assert_eq!(alloc::format!("{}", PinName(20)), "GPIOH_4");
            assert_eq!(alloc::format!("{}", PinName(30)), "pin 30");
        }
    );

    crate::ktest!(
        fn meson_gpio_output_sequence_and_read_back() {
            let out = Output {
                regs: pin_regs(GPIO, MUX, 22).unwrap(),
                active_low: false,
                windows: [GPIO, MUX],
            };
            let mut io = Recorder::new(&[
                (0xFF63_46EC, 0x2222_2222),
                (0xFF63_4464, 0xFFFF_FFFF),
                (0xFF63_446C, 0x40),
            ]);
            out.configure(&mut io, true);
            assert_eq!(
                io.ops,
                [
                    Op::W(0xFF63_46EC, 0x2022_2222),
                    Op::W(0xFF63_4468, 0x40),
                    Op::W(0xFF63_4464, 0xFFFF_FFBF),
                ]
            );
            assert_eq!(
                out.read_back(&mut io),
                PinState {
                    mux: 0,
                    output: true,
                    out_high: true,
                    level_high: true
                }
            );
            let low = Output {
                active_low: true,
                ..out
            };
            low.set(&mut io, true);
            assert_eq!(io.ops[3], Op::W(0xFF63_4468, 0));
        }
    );

    fn tree(edit: impl FnOnce(&mut Tree)) -> alloc::vec::Vec<u8> {
        m5_tree(edit)
    }

    const PHY1: &str = "/soc/bus@ff600000/phy@3a000";
    const VL: &str = "/regulator-vl_pwr_en";
    const HOG: &str = "/soc/bus@ff600000/bus@34400/pinctrl@40/bank@40/usb-hub-hog";

    fn supply_of(blob: &[u8]) -> Result<Option<(u32, bool, u32)>, GpioError> {
        let f = Fdt::new(blob).unwrap();
        let phy = f.find_path(PHY1).unwrap();
        Ok(phy_supply(&f, &phy)?.map(|s| (s.out.regs.pin, s.out.active_low, s.startup_us)))
    }

    fn hog_of(blob: &[u8]) -> Result<Option<(u32, bool, bool)>, GpioError> {
        let f = Fdt::new(blob).unwrap();
        Ok(find_hog(&f, &["usb-hub-reset"])?.map(|h| (h.out.regs.pin, h.out.active_low, h.value)))
    }

    crate::ktest!(
        fn meson_gpio_regulator_from_phy_supply() {
            assert_eq!(supply_of(&tree(|_| {})), Ok(Some((22, false, 0))));
            // Polarity is enable-active-high's, whatever the flags cell says.
            let b = tree(|t| {
                let v = t.node_mut(VL).unwrap();
                v.remove_prop("enable-active-high");
                v.set_u32("startup-delay-us", 5000);
            });
            assert_eq!(supply_of(&b), Ok(Some((22, true, 5000))));
            let b = tree(|t| {
                t.node_mut(VL)
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO, 22, 1]))
            });
            assert_eq!(supply_of(&b), Ok(Some((22, false, 0))));
            // `gpios` works as well as `gpio`.
            let b = tree(|t| {
                let v = t.node_mut(VL).unwrap();
                v.remove_prop("gpio");
                v.set_prop("gpios", &cells(&[PH_GPIO, 21, 0]));
            });
            assert_eq!(supply_of(&b), Ok(Some((21, false, 0))));
            // PHY0's dc_in: no GPIO, nothing to switch; no phy-supply at all: the same.
            let f_blob = tree(|_| {});
            let f = Fdt::new(&f_blob).unwrap();
            let phy0 = f.find_path("/soc/bus@ff600000/phy@36000").unwrap();
            assert!(phy_supply(&f, &phy0).unwrap().is_none());
            let b = tree(|t| {
                t.node_mut(PHY1).unwrap().remove_prop("phy-supply");
            });
            assert_eq!(supply_of(&b), Ok(None));
            // Refused: open drain flag, no facts for the pin, the AO controller, a 3-cell
            // controller, a regulator whose own supply is switched, gpio-ranges not 1:1.
            let b = tree(|t| {
                t.node_mut(VL)
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO, 22, 4]))
            });
            assert_eq!(supply_of(&b), Err(GpioError::Flags(4)));
            let b = tree(|t| {
                t.node_mut(VL)
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO, 30, 0]))
            });
            assert_eq!(supply_of(&b), Err(GpioError::NoFacts(30)));
            let b = tree(|t| {
                t.node_mut(VL)
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO_AO, 3, 0]))
            });
            assert_eq!(supply_of(&b), Err(GpioError::Unsupported));
            let b = tree(|t| {
                t.node_mut("/soc/bus@ff600000/bus@34400/pinctrl@40/bank@40")
                    .unwrap()
                    .set_u32("#gpio-cells", 3);
                t.node_mut(VL)
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO, 22, 0, 0]));
            });
            assert_eq!(supply_of(&b), Err(GpioError::BadCells(3)));
            let b = tree(|t| {
                t.node_mut("/regulator-dc_in")
                    .unwrap()
                    .set_prop("gpio", &cells(&[PH_GPIO, 21, 0]));
            });
            assert_eq!(supply_of(&b), Err(GpioError::Upstream));
            let b = tree(|t| {
                t.node_mut("/soc/bus@ff600000/bus@34400/pinctrl@40/bank@40")
                    .unwrap()
                    .set_prop("gpio-ranges", &cells(&[2, 0, 10, 86]));
            });
            assert_eq!(supply_of(&b), Err(GpioError::Ranges(22)));
            let b = tree(|t| {
                t.node_mut(VL)
                    .unwrap()
                    .set_str("compatible", "regulator-gpio");
            });
            assert_eq!(supply_of(&b), Err(GpioError::Unsupported));
        }
    );

    crate::ktest!(
        fn meson_gpio_hub_reset_hog() {
            assert_eq!(hog_of(&tree(|_| {})), Ok(Some((20, false, true))));
            // Found by node name too; active-low flag kept; output-low.
            let b = tree(|t| {
                let h = t.node_mut(HOG).unwrap();
                h.remove_prop("line-name");
                h.remove_prop("output-high");
                h.set_prop("output-low", &[]);
                h.set_prop("gpios", &cells(&[20, 1]));
            });
            let f = Fdt::new(&b).unwrap();
            let h = find_hog(&f, &["usb-hub-reset", "usb-hub-hog"])
                .unwrap()
                .unwrap();
            assert_eq!(
                (h.name, h.out.active_low, h.value),
                ("usb-hub-hog", true, false)
            );
            // Absent: none. An input hog, two lines, no facts: refused.
            let b = tree(|t| {
                t.node_mut(HOG).unwrap().set_str("line-name", "other");
            });
            assert_eq!(hog_of(&b), Ok(None));
            let b = tree(|t| {
                let h = t.node_mut(HOG).unwrap();
                h.remove_prop("output-high");
                h.set_prop("input", &[]);
            });
            assert_eq!(hog_of(&b), Err(GpioError::HogNotOutput));
            let b = tree(|t| {
                t.node_mut(HOG)
                    .unwrap()
                    .set_prop("gpios", &cells(&[20, 0, 22, 0]));
            });
            assert_eq!(hog_of(&b), Err(GpioError::HogLines));
            let b = tree(|t| {
                t.node_mut(HOG).unwrap().set_prop("gpios", &cells(&[30, 0]));
            });
            assert_eq!(hog_of(&b), Err(GpioError::NoFacts(30)));
        }
    );
}
