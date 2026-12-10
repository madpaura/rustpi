//! Amlogic SM1 "EE" power domains (`amlogic,meson-sm1-pwrc`, a child of the HHI system
//! controller on the Banana Pi BPI-M5): switching one on, as Linux's `meson_ee_pwrc_on` does.
//!
//! A domain is three controls: its bit in AO_RTI_GEN_PWR_SLEEP0 (1 = powered off), the same
//! bit in AO_RTI_GEN_PWR_ISO0 (1 = outputs isolated), and memory power-down bits in
//! HHI_MEM_PD_REG*. The AO registers are in the block named by the controller's
//! `amlogic,ao-sysctrl` phandle (0xFF80_0000), the memory ones in its parent HHI block
//! (0xFF63_C000). Power on: clear the sleep bit, 20 us, clear the memory bits, 20 us, clear the
//! isolation bit. Linux considers a domain on when its sleep bit reads 0 and then leaves it
//! alone, isolation included; so does [`Domain::power_on`] (the log shows all three).
//!
//! Only the domains whose register facts are in the fact sheets are known: USB
//! (`docs/bpi-m5-usb.md`) and ETH, a memory-only domain (`docs/bpi-m5-net-mmc.md` A.2: no sleep or
//! isolation bit; on when its memory bits are clear). Any other id is refused rather than guessed.

use vibe_fdt::{Fdt, Node};

use crate::drivers::meson_usb::{Io, SpecError, phandle_args, update};

pub const COMPATIBLE: &str = "amlogic,meson-sm1-pwrc";
const HHI_COMPATIBLE: &str = "amlogic,meson-gx-hhi-sysctrl";
const AO_COMPATIBLE: &str = "amlogic,meson-gx-ao-sysctrl";
const AO_RTI_GEN_PWR_SLEEP0: u64 = 0xE8;
const AO_RTI_GEN_PWR_ISO0: u64 = 0xEC;
const HHI_MEM_PD_REG0: u64 = 0x100;
/// Linux waits this long after clearing the sleep bit and after the memory bits.
const STEP_US: u32 = 20;

/// Serialises read-modify-writes of the AO power registers (SLEEP0, ISO0), which every domain
/// shares: this driver's, and the video decoder's own VDEC_1 bit (`meson_vdec`).
pub static AO_LOCK: crate::sync::SpinLock<()> = crate::sync::SpinLock::new(());

fn ao_update(io: &mut dyn Io, pa: u64, clear: u32, set: u32) {
    let _g = AO_LOCK.lock();
    update(io, pa, clear, set);
}

/// What is known of one domain.
struct Facts {
    /// The device tree's domain id (Linux `dt-bindings/power/meson-sm1-power.h`).
    id: u32,
    name: &'static str,
    /// Bit in SLEEP0 and ISO0 (Linux `SM1_EE_PD(bit)`); `None` for a memory-only domain.
    bit: Option<u32>,
    /// Bits of HHI_MEM_PD_REG0.
    mem_mask: u32,
}

/// `PWRC_SM1_USB_ID` = 2: domain "USB", `SM1_EE_PD(17)`, memory `{HHI_MEM_PD_REG0,
/// GENMASK(31, 30)}`, no domain reset or clock.
/// `PWRC_SM1_ETH_ID` = 6: domain "ETH", `MEM_PD("ETH", meson_pwrc_mem_eth)`: memory
/// `{HHI_MEM_PD_REG0, GENMASK(3, 2)}` only, no sleep or isolation bit (`docs/bpi-m5-net-mmc.md`
/// A.2 step 1).
const SM1_DOMAINS: &[Facts] = &[
    Facts {
        id: 2,
        name: "USB",
        bit: Some(17),
        mem_mask: 0xC000_0000,
    },
    Facts {
        id: 6,
        name: "ETH",
        bit: None,
        mem_mask: 0x0000_000C,
    },
];

/// One domain's registers, by physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Domain {
    pub name: &'static str,
    pub id: u32,
    pub sleep: u64,
    pub iso: u64,
    pub mask: u32,
    pub mem: u64,
    pub mem_mask: u32,
    /// The AO RTI and HHI blocks `(address, size)`.
    pub windows: [(u64, u64); 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PwrcError {
    /// No usable `power-domains` entry.
    Spec(SpecError),
    /// The provider is not an available `amlogic,meson-sm1-pwrc`.
    NotSupported,
    /// The specifier does not have exactly one cell.
    BadCells(usize),
    /// A domain id without register facts here.
    UnknownDomain(u32),
    /// No usable `amlogic,ao-sysctrl` block.
    NoAo,
    /// The controller's parent is not a usable HHI block.
    NoHhi,
    /// After switching on, a control still reads off (the values read back).
    Stuck(State),
}

/// The three controls as read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub sleep: u32,
    pub iso: u32,
    pub mem: u32,
}

fn block<'a>(fdt: &'a Fdt<'a>, n: &Node<'a>, need: u64) -> Option<(u64, u64)> {
    fdt.translate_reg(n)
        .next()
        .filter(|&(_, len)| need + 4 <= len)
}

/// The power domain `consumer`'s `power-domains` names.
pub fn resolve<'a>(fdt: &'a Fdt<'a>, consumer: &Node<'a>) -> Result<Domain, PwrcError> {
    let spec = phandle_args(fdt, consumer, "power-domains", "#power-domain-cells", 0)
        .map_err(PwrcError::Spec)?;
    let pwrc = spec.node;
    if !pwrc.is_compatible(COMPATIBLE) || !fdt.is_available(&pwrc) {
        return Err(PwrcError::NotSupported);
    }
    let &[id] = spec.cells() else {
        return Err(PwrcError::BadCells(spec.cells().len()));
    };
    let facts = SM1_DOMAINS
        .iter()
        .find(|d| d.id == id)
        .ok_or(PwrcError::UnknownDomain(id))?;
    let hhi = fdt
        .parent_of(&pwrc)
        .filter(|p| p.is_compatible(HHI_COMPATIBLE))
        .ok_or(PwrcError::NoHhi)?;
    let hhi = block(fdt, &hhi, HHI_MEM_PD_REG0).ok_or(PwrcError::NoHhi)?;
    let ao = pwrc
        .prop_u32("amlogic,ao-sysctrl")
        .and_then(|ph| fdt.find_phandle(ph))
        .filter(|n| n.is_compatible(AO_COMPATIBLE))
        .ok_or(PwrcError::NoAo)?;
    let ao = block(fdt, &ao, AO_RTI_GEN_PWR_ISO0).ok_or(PwrcError::NoAo)?;
    Ok(Domain {
        name: facts.name,
        id,
        sleep: ao.0 + AO_RTI_GEN_PWR_SLEEP0,
        iso: ao.0 + AO_RTI_GEN_PWR_ISO0,
        mask: facts.bit.map_or(0, |b| 1 << b),
        mem: hhi.0 + HHI_MEM_PD_REG0,
        mem_mask: facts.mem_mask,
        windows: [ao, hhi],
    })
}

impl Domain {
    pub fn state(&self, io: &mut dyn Io) -> State {
        State {
            sleep: io.read(self.sleep),
            iso: io.read(self.iso),
            mem: io.read(self.mem),
        }
    }

    /// On as Linux judges it: the sleep bit clear (a memory-only domain: its memory bits clear).
    pub fn is_on(&self, s: &State) -> bool {
        if self.mask == 0 {
            return s.mem & self.mem_mask == 0;
        }
        s.sleep & self.mask == 0
    }

    /// Switches the domain on unless it is on already. Returns the state before and after.
    pub fn power_on(&self, io: &mut dyn Io) -> Result<(State, State), PwrcError> {
        let before = self.state(io);
        if self.is_on(&before) {
            return Ok((before, before));
        }
        if self.mask == 0 {
            // Memory-only (ETH): 20 us, memory bits cleared, 20 us.
            io.delay_us(STEP_US);
            update(io, self.mem, self.mem_mask, 0);
            io.delay_us(STEP_US);
            let after = self.state(io);
            if after.mem & self.mem_mask != 0 {
                return Err(PwrcError::Stuck(after));
            }
            return Ok((before, after));
        }
        ao_update(io, self.sleep, self.mask, 0);
        io.delay_us(STEP_US);
        update(io, self.mem, self.mem_mask, 0);
        io.delay_us(STEP_US);
        ao_update(io, self.iso, self.mask, 0);
        let after = self.state(io);
        if after.sleep & self.mask != 0
            || after.iso & self.mask != 0
            || after.mem & self.mem_mask != 0
        {
            return Err(PwrcError::Stuck(after));
        }
        Ok((before, after))
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use super::*;
    use crate::drivers::meson_usb::testing::{Op, PH_PWRC, Recorder, m5_tree};

    fn glue_domain(edit: impl FnOnce(&mut vibe_fdt::tree::Tree)) -> Result<Domain, PwrcError> {
        let blob = m5_tree(edit);
        let f = Fdt::new(&blob).unwrap();
        let glue = f
            .find_compatible("amlogic,meson-g12a-usb-ctrl")
            .next()
            .unwrap();
        resolve(&f, &glue)
    }

    crate::ktest!(
        fn meson_pwrc_usb_domain_registers() {
            let d = glue_domain(|_| {}).unwrap();
            assert_eq!(
                (d.name, d.sleep, d.iso, d.mask, d.mem, d.mem_mask),
                (
                    "USB",
                    0xFF80_00E8,
                    0xFF80_00EC,
                    1 << 17,
                    0xFF63_C100,
                    0xC000_0000
                )
            );
            assert_eq!(d.windows, [(0xFF80_0000, 0x100), (0xFF63_C000, 0x400)]);
            let set = |n: u32| {
                move |t: &mut vibe_fdt::tree::Tree| {
                    t.node_mut("/soc/usb@ffe09000")
                        .unwrap()
                        .set_prop("power-domains", &vibe_fdt::tree::cells(&[PH_PWRC, n]));
                }
            };
            assert_eq!(glue_domain(set(3)), Err(PwrcError::UnknownDomain(3)));
            assert_eq!(glue_domain(set(0)), Err(PwrcError::UnknownDomain(0)));
            assert_eq!(
                glue_domain(|t| {
                    t.node_mut("/soc/bus@ff600000/bus@3c000/system-controller@0/power-controller")
                        .unwrap()
                        .set_str("compatible", "amlogic,meson-g12a-pwrc");
                }),
                Err(PwrcError::NotSupported)
            );
            assert_eq!(
                glue_domain(|t| {
                    t.node_mut("/soc/bus@ff600000/bus@3c000/system-controller@0/power-controller")
                        .unwrap()
                        .remove_prop("amlogic,ao-sysctrl");
                }),
                Err(PwrcError::NoAo)
            );
            assert_eq!(
                glue_domain(|t| {
                    t.node_mut("/soc/usb@ffe09000")
                        .unwrap()
                        .remove_prop("power-domains");
                }),
                Err(PwrcError::Spec(SpecError::Missing))
            );
        }
    );

    crate::ktest!(
        fn meson_pwrc_power_on_sequence() {
            let d = glue_domain(|_| {}).unwrap();
            // Off: sleep bit, memory bits, isolation bit cleared in that order, 20 us apart;
            // other bits untouched.
            let mut io = Recorder::new(&[
                (0xFF80_00E8, 0xFFFF_FFFF),
                (0xFF80_00EC, 0x0002_0001),
                (0xFF63_C100, 0xFFFF_FFFF),
            ]);
            let (before, after) = d.power_on(&mut io).unwrap();
            assert!(!d.is_on(&before) && d.is_on(&after));
            assert_eq!(
                io.ops,
                [
                    Op::W(0xFF80_00E8, 0xFFFD_FFFF),
                    Op::D(20),
                    Op::W(0xFF63_C100, 0x3FFF_FFFF),
                    Op::D(20),
                    Op::W(0xFF80_00EC, 0x0000_0001),
                ]
            );
            // On already: nothing written, even with isolation set (as Linux).
            let mut io = Recorder::new(&[(0xFF80_00E8, 0), (0xFF80_00EC, 0x0002_0000)]);
            let (before, _) = d.power_on(&mut io).unwrap();
            assert!(d.is_on(&before) && io.ops.is_empty());
        }
    );
}
