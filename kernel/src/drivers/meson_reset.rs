//! Amlogic AXG/G12/SM1 reset controller (`amlogic,meson-axg-reset`, 0xFFD0_1004 on the
//! Banana Pi BPI-M5): 256 lines in 8 banks of 32.
//!
//! Each line has two controls (Linux `reset-meson-common.c`, `meson8b_param`):
//!
//! * a **pulse** register per bank, base + (id / 32) * 4: writing `1 << (id % 32)` gives that
//!   line one reset pulse (a plain write; the other bits written 0 do nothing). Linux writes it
//!   and goes on without waiting; whether it self-clears and how long the pulse lasts is not
//!   documented.
//! * a **level** register per bank, base + 0x7C + (id / 32) * 4, active low: bit 0 holds the
//!   line in reset, 1 releases it. A pulse is only meaningful on a released line, so a driver
//!   releases the level first ([`Line::deassert`]).
//!
//! Lines are resolved from a consumer's `resets` phandle and cell (and `reset-names`), never
//! by number alone; the registers are accessed through [`Io`] so the USB bring-up's sequence
//! can be recorded in the self-tests.

use vibe_fdt::{Fdt, Node};

use crate::drivers::meson_usb::{Io, SpecError, phandle_args, update};

pub const COMPATIBLE: &str = "amlogic,meson-axg-reset";
/// Lines the controller has.
pub const LINES: u32 = 256;
/// The level registers, from the controller's base.
const LEVEL_OFFSET: u64 = 0x7C;

/// One reset line: its id and the physical addresses and bit of its two controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Line {
    pub id: u32,
    pub pulse: u64,
    pub level: u64,
    pub mask: u32,
    /// The controller's register block `(address, size)`.
    pub window: (u64, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetError {
    /// The consumer's `resets`/`reset-names` do not give this line.
    Spec(SpecError),
    /// `reset-names` has no entry with the name asked for.
    NoName,
    /// The provider is not an available `amlogic,meson-axg-reset`.
    NotSupported,
    /// The specifier does not have exactly one cell (the id).
    BadCells(usize),
    /// The controller has no translatable `reg`.
    NoReg,
    /// The id is beyond the controller's lines or its `reg`.
    BadId(u32),
}

/// The registers of line `id` on a controller whose block is `[base, base + len)`.
pub fn line_at(base: u64, len: u64, id: u32) -> Result<Line, ResetError> {
    if id >= LINES {
        return Err(ResetError::BadId(id));
    }
    let bank = (id / 32) as u64 * 4;
    if LEVEL_OFFSET + bank + 4 > len {
        return Err(ResetError::BadId(id));
    }
    Ok(Line {
        id,
        pulse: base + bank,
        level: base + LEVEL_OFFSET + bank,
        mask: 1 << (id % 32),
        window: (base, len),
    })
}

/// The reset line `consumer` names: the `reset-names` entry `name` when the node has
/// `reset-names` (else the first `resets` entry).
pub fn resolve<'a>(
    fdt: &'a Fdt<'a>,
    consumer: &Node<'a>,
    name: Option<&str>,
) -> Result<Line, ResetError> {
    let index = match name {
        Some(n) if consumer.prop("reset-names").is_some() => consumer
            .prop_strs("reset-names")
            .position(|s| s == n)
            .ok_or(ResetError::NoName)?,
        _ => 0,
    };
    let spec =
        phandle_args(fdt, consumer, "resets", "#reset-cells", index).map_err(ResetError::Spec)?;
    let ctrl = spec.node;
    if !ctrl.is_compatible(COMPATIBLE) || !fdt.is_available(&ctrl) {
        return Err(ResetError::NotSupported);
    }
    let &[id] = spec.cells() else {
        return Err(ResetError::BadCells(spec.cells().len()));
    };
    let (base, len) = fdt.translate_reg(&ctrl).next().ok_or(ResetError::NoReg)?;
    line_at(base, len, id)
}

impl Line {
    /// One reset pulse (Linux `reset_control_reset`).
    pub fn pulse(&self, io: &mut dyn Io) {
        io.write(self.pulse, self.mask);
    }

    /// Releases the line's level (Linux `reset_control_deassert`).
    pub fn deassert(&self, io: &mut dyn Io) {
        update(io, self.level, 0, self.mask);
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use super::*;
    use crate::drivers::meson_usb::testing::{Op, PH_RESET, Recorder, m5_tree};

    crate::ktest!(
        fn meson_reset_id_to_register_and_bit() {
            let (b, l) = (0xFFD0_1004, 0x9C);
            let at = |id| {
                let x = line_at(b, l, id).unwrap();
                (x.pulse, x.level, x.mask)
            };
            assert_eq!(at(34), (0xFFD0_1008, 0xFFD0_1084, 1 << 2));
            assert_eq!(at(48), (0xFFD0_1008, 0xFFD0_1084, 1 << 16));
            assert_eq!(at(49), (0xFFD0_1008, 0xFFD0_1084, 1 << 17));
            assert_eq!(at(14), (0xFFD0_1004, 0xFFD0_1080, 1 << 14));
            assert_eq!(at(255), (0xFFD0_1020, 0xFFD0_109C, 1 << 31));
            assert_eq!(line_at(b, l, 256), Err(ResetError::BadId(256)));
            // A reg too short for the last bank's level register.
            assert_eq!(line_at(b, 0x98, 255), Err(ResetError::BadId(255)));
        }
    );

    crate::ktest!(
        fn meson_reset_resolved_from_consumers() {
            let blob = m5_tree(|_| {});
            let f = Fdt::new(&blob).unwrap();
            let glue = f
                .find_compatible("amlogic,meson-g12a-usb-ctrl")
                .next()
                .unwrap();
            let l = resolve(&f, &glue, None).unwrap();
            assert_eq!((l.id, l.window), (34, (0xFFD0_1004, 0x9C)));
            let phy1 = f.find_path("/soc/bus@ff600000/phy@3a000").unwrap();
            assert_eq!(resolve(&f, &phy1, Some("phy")).unwrap().id, 49);
            assert_eq!(resolve(&f, &phy1, Some("other")), Err(ResetError::NoName));
            // Pulse and release: exactly one write each, the release a read-modify-write.
            let mut io = Recorder::new(&[(0xFFD0_1084, 0x0000_0001)]);
            l.deassert(&mut io);
            l.pulse(&mut io);
            assert_eq!(
                io.ops,
                [Op::W(0xFFD0_1084, 0x0000_0005), Op::W(0xFFD0_1008, 0x4)]
            );
            // Wrong provider, wrong cell count, unavailable controller.
            let blob = m5_tree(|t| {
                let p = t.node_mut("/soc/bus@ff600000/phy@3a000").unwrap();
                p.set_prop("resets", &vibe_fdt::tree::cells(&[5]));
            });
            let f = Fdt::new(&blob).unwrap();
            let phy1 = f.find_path("/soc/bus@ff600000/phy@3a000").unwrap();
            assert_eq!(
                resolve(&f, &phy1, Some("phy")),
                Err(ResetError::Spec(SpecError::NoCellCount))
            );
            let blob = m5_tree(|t| {
                let r = t
                    .node_mut("/soc/bus@ffd00000/reset-controller@1004")
                    .unwrap();
                r.set_u32("#reset-cells", 2);
                t.node_mut("/soc/usb@ffe09000")
                    .unwrap()
                    .set_prop("resets", &vibe_fdt::tree::cells(&[PH_RESET, 34, 0]));
            });
            let f = Fdt::new(&blob).unwrap();
            let glue = f
                .find_compatible("amlogic,meson-g12a-usb-ctrl")
                .next()
                .unwrap();
            assert_eq!(resolve(&f, &glue, None), Err(ResetError::BadCells(2)));
            let blob = m5_tree(|t| {
                t.node_mut("/soc/bus@ffd00000")
                    .unwrap()
                    .set_str("status", "disabled");
            });
            let f = Fdt::new(&blob).unwrap();
            let glue = f
                .find_compatible("amlogic,meson-g12a-usb-ctrl")
                .next()
                .unwrap();
            assert_eq!(resolve(&f, &glue, None), Err(ResetError::NotSupported));
        }
    );
}
