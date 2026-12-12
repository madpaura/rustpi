//! The Raspberry Pi 4 Model B (BCM2711): QEMU `raspi4b` (`--board rpi4`). The port's plan and
//! the board's facts: `docs/rpi4-port.md`.
//!
//! Unlike `rpi3.rs`, which writes a small tree of its own for `raspi3b`, the Pi 4 boots with the
//! real device tree from `firmware/rpi/boot` (QEMU adds the memory, initrd and command line, and
//! disables the nodes it has no model for), changed only the way the card's
//! `dtoverlay=disable-bt` changes it on the board: the PL011 becomes `serial0`, the console.

use std::path::{Path, PathBuf};

use vibe_fdt::tree::Tree;

/// QEMU `raspi4b`'s CPUs (fixed by the machine).
pub const CPUS: u32 = 4;
/// RAM given to `raspi4b` (it models the 1, 2, 4 and 8 GiB boards; 2 GiB is the smallest with
/// RAM above the 1 GiB hole).
pub const MEM_MB: u32 = 2048;

/// The PL011 and the mini UART, by path under `/soc`.
const PL011: &str = "/soc/serial@7e201000";
const MINI_UART: &str = "/soc/serial@7e215040";

/// The firmware's tree with the console on the PL011.
pub fn tree() -> Result<Tree, String> {
    let p = root().join("firmware/rpi/boot/bcm2711-rpi-4-b.dtb");
    let blob = std::fs::read(&p)
        .map_err(|e| format!("{}: {e} (firmware/rpi: see its README.md)", p.display()))?;
    let mut t = Tree::from_blob(&blob).map_err(|e| format!("{}: {e:?}", p.display()))?;
    let aliases = t
        .root
        .child_mut("aliases")
        .ok_or("bcm2711-rpi-4-b.dtb: no /aliases")?;
    aliases.set_str("serial0", PL011);
    aliases.set_str("serial1", MINI_UART);
    Ok(t)
}

/// Writes `rpi4.dtb` into `dir` (the profile directory, `target/vibeos/<profile>`).
pub fn write_dtb(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let p = dir.join("rpi4.dtb");
    std::fs::write(&p, tree()?.to_blob()).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_fdt::Fdt;

    #[test]
    fn console_is_the_pl011_and_the_gic_is_the_root_controller() {
        let blob = tree().unwrap().to_blob();
        let f = Fdt::new(&blob).unwrap();
        assert_eq!(f.alias("serial0"), Some(PL011));
        assert_eq!(
            f.chosen().unwrap().prop_str("stdout-path"),
            Some("serial0:115200n8")
        );
        let ph = f.root().unwrap().prop_u32("interrupt-parent").unwrap();
        assert!(f.find_phandle(ph).unwrap().is_compatible("arm,gic-400"));
    }
}
