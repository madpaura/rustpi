//! Self-tests: the probe on a tree shaped like the board's (U-Boot's node as printed on the
//! bench), the boot option, and the whole decode check of `vibe-vdec` against its simulated
//! decoder in the kernel (no_std, the kernel's allocator), as the board runs it.

use alloc::vec::Vec;

use vibe_fdt::Fdt;
use vibe_fdt::tree::{cells, reg};
use vibe_vdec::check::{self, Source};
use vibe_vdec::session::Config;
use vibe_vdec::sim::Sim;
use vibe_vdec::synth::Spec;

use super::{Options, find};
use crate::drivers::meson_usb::testing::{PH_GIC, PH_RESET, PH_RTI, m5_tree};

fn strs(list: &[&str]) -> Vec<u8> {
    let mut v = Vec::new();
    for s in list {
        v.extend_from_slice(s.as_bytes());
        v.push(0);
    }
    v
}

/// The node exactly as U-Boot 2024.07's tree has it on the bench (`fdt print`).
fn with_vdec(edit: impl FnOnce(&mut vibe_fdt::tree::Tree)) -> Vec<u8> {
    m5_tree(|t| {
        let n = t.ensure("/soc/video-decoder@ff620000");
        n.set_str("compatible", "amlogic,sm1-vdec");
        n.set_prop(
            "reg",
            &reg(2, 2, &[(0xFF62_0000, 0x1_0000), (0xFFD0_E180, 0xE4)]),
        );
        n.set_prop("reg-names", &strs(&["dos", "esparser"]));
        n.set_prop("interrupts", &cells(&[0, 44, 1, 0, 32, 1]));
        n.set_prop("interrupt-names", &strs(&["vdec", "esparser"]));
        n.set_u32("amlogic,ao-sysctrl", PH_RTI);
        n.set_prop("resets", &cells(&[PH_RESET, 40]));
        n.set_str("reset-names", "esparser");
        let _ = PH_GIC;
        edit(t);
    })
}

crate::ktest!(
    fn meson_vdec_probe_from_the_boards_tree() {
        let blob = with_vdec(|_| {});
        let f = Fdt::new(&blob).unwrap();
        let d = find(&f).unwrap().unwrap();
        assert_eq!(d.dos, (0xFF62_0000, 0x1_0000));
        assert_eq!(d.parser, (0xFFD0_E180, 0xE4));
        assert_eq!(d.ao.0, 0xFF80_0000);
        assert_eq!(
            (d.reset.id, d.reset.pulse, d.reset.mask),
            (40, 0xFFD0_1008, 1 << 8)
        );
        assert_eq!((d.irq_vdec.intid, d.irq_parser.intid), (76, 64));
        // Disabled, absent, G12A, a missing piece: no probe (silent), or a reason.
        let blob = with_vdec(|t| {
            t.node_mut("/soc/video-decoder@ff620000")
                .unwrap()
                .set_str("status", "disabled");
        });
        assert!(find(&Fdt::new(&blob).unwrap()).unwrap().is_none());
        let blob = m5_tree(|_| {});
        assert!(find(&Fdt::new(&blob).unwrap()).unwrap().is_none());
        let blob = with_vdec(|t| {
            t.node_mut("/soc/video-decoder@ff620000")
                .unwrap()
                .set_str("compatible", "amlogic,g12a-vdec");
        });
        assert!(find(&Fdt::new(&blob).unwrap()).is_err());
        let blob = with_vdec(|t| {
            t.node_mut("/soc/video-decoder@ff620000")
                .unwrap()
                .remove_prop("amlogic,ao-sysctrl");
        });
        assert!(find(&Fdt::new(&blob).unwrap()).is_err());
        let blob = with_vdec(|t| {
            t.node_mut("/soc/video-decoder@ff620000")
                .unwrap()
                .set_prop("reg-names", &strs(&["esparser", "dos"]));
        });
        // Named, not positional: the names swap the blocks, and the "dos" block is then too small.
        assert!(find(&Fdt::new(&blob).unwrap()).is_err());
    }
);

crate::ktest!(
    fn meson_vdec_boot_option() {
        assert_eq!(Options::parse(None), Ok(Options::default()));
        let o = Options::parse(Some("test,mem:96,trace")).unwrap();
        assert!(o.test && o.trace && !o.off && o.mem_mib == Some(96));
        assert!(Options::parse(Some("off")).unwrap().off);
        assert!(Options::parse(Some("mem:8")).is_err());
        assert!(Options::parse(Some("fast")).is_err());
    }
);

crate::ktest!(
    fn meson_vdec_check_against_the_simulated_decoder() {
        // The board's check, small: a cropped size twice in one simulator, then a stream cut
        // inside a picture. Memory above the firmware's 16 MiB workspace offset.
        let fw = Sim::fake_firmware();
        let mut sim = Sim::new(0x1000_0000, 6 << 20, &fw);
        let cfg = Config {
            fifo_size: 1 << 20,
            ..Config::default()
        };
        let spec = Spec::new(100, 72, 12, 5, 7);
        for _ in 0..2 {
            let r = check::run(&mut sim, &fw, cfg, &Source::Generated(spec));
            assert!(r.pass(), "{}", check::summary("sim", &r));
            assert_eq!(r.matches, 12);
            assert_eq!(sim.allocated_bytes(), 0);
        }
        let s = vibe_vdec::synth::stream(spec).unwrap();
        let aus = vibe_vdec::annexb::access_units(&s);
        let cut = (aus[5].0 + aus[5].1) / 2;
        let r = check::run(&mut sim, &fw, cfg, &Source::Truncated(spec, cut));
        assert!(r.pass(), "{}", check::summary("truncated", &r));
        assert!(sim.violations.is_empty(), "{:?}", sim.violations);
        assert!(!sim.powered());
    }
);
