use alloc::vec::Vec;

use crate::tree::{Tree, TreeNode, cells, reg};
use crate::{DtbError, Fdt, IrqSpec, ReservedRegion, Trigger};

/// A device tree dumped by QEMU 11.1 (`-machine virt,gic-version=3,dumpdtb=...` with ramfb and
/// virtio-gpu-device), trimmed to its `totalsize`.
const QEMU_VIRT: &[u8] = include_bytes!("../testdata/qemu-virt.dtb");

fn sample() -> Tree {
    let mut t = Tree::new();
    t.reservations.push((0x4000_0000, 0x1000));
    t.root.set_str("compatible", "test,board");
    let mem = t.ensure("/memory@40000000");
    mem.set_str("device_type", "memory");
    mem.set_prop("reg", &reg(2, 2, &[(0x4000_0000, 0x2000_0000)]));
    let soc = t.ensure("/soc");
    soc.set_u32("#address-cells", 1);
    soc.set_u32("#size-cells", 1);
    let uart = soc.child_or_insert("uart@1000");
    uart.set_prop("compatible", b"arm,pl011\0arm,primecell\0");
    uart.set_prop("reg", &reg(1, 1, &[(0x1000, 0x100), (0x2000, 0x10)]));
    uart.set_prop("interrupts", &cells(&[0, 1, 4, 1, 14, 1]));
    let ch = t.ensure("/chosen");
    ch.set_str("bootargs", "scale=150 res=1920x1200");
    ch.set_u64("linux,initrd-start", 0x4800_0000);
    ch.set_u32("linux,initrd-end", 0x4900_0000);
    t
}

#[test]
fn write_then_read() {
    let blob = sample().to_blob();
    let f = Fdt::new(&blob).unwrap();
    assert_eq!(f.total_size(), blob.len());
    assert_eq!(
        f.mem_reservations().collect::<Vec<_>>(),
        [(0x4000_0000, 0x1000)]
    );
    assert_eq!(f.bootargs(), "scale=150 res=1920x1200");
    assert_eq!(f.initrd(), Some((0x4800_0000, 0x4900_0000)));
    assert_eq!(
        f.memory_regions().collect::<Vec<_>>(),
        [(0x4000_0000, 0x2000_0000)]
    );
    let uart = f.find_compatible("arm,primecell").next().unwrap();
    assert_eq!(uart.name(), "uart@1000");
    assert_eq!(uart.depth(), 2);
    assert_eq!(
        uart.reg().collect::<Vec<_>>(),
        [(0x1000, 0x100), (0x2000, 0x10)]
    );
    assert_eq!(
        uart.interrupts().collect::<Vec<_>>(),
        [
            IrqSpec {
                intid: 33,
                trigger: Trigger::Level
            },
            IrqSpec {
                intid: 30,
                trigger: Trigger::Edge
            }
        ]
    );
    assert!(f.find_path("/soc/uart").is_some());
    assert!(f.find_path("/soc/uart@2000").is_none());
    assert_eq!(f.root().unwrap().children().count(), 3);
}

#[test]
fn round_trip_is_stable() {
    let t = sample();
    let blob = t.to_blob();
    let t2 = Tree::from_blob(&blob).unwrap();
    assert_eq!(t, t2);
    assert_eq!(blob, t2.to_blob());
}

#[test]
fn qemu_blob_round_trips() {
    let f = Fdt::new(QEMU_VIRT).unwrap();
    let t = Tree::from_fdt(&f).unwrap();
    let blob = t.to_blob();
    let g = Fdt::new(&blob).unwrap();
    // Same nodes, names, properties and cells as seen by the reader.
    let a: Vec<_> = f
        .nodes()
        .map(|n| {
            (
                n.name(),
                n.depth(),
                n.props().map(|p| (p.name, p.value)).collect::<Vec<_>>(),
            )
        })
        .collect();
    let b: Vec<_> = g
        .nodes()
        .map(|n| {
            (
                n.name(),
                n.depth(),
                n.props().map(|p| (p.name, p.value)).collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(a, b);
    assert!(a.len() > 20);
    assert_eq!(Tree::from_blob(&blob).unwrap(), t);
    // What the kernel and loader look for is there.
    let fw = f.find_compatible("qemu,fw-cfg-mmio").next().unwrap();
    assert_eq!(fw.reg().next(), Some((0x0902_0000, 0x18)));
    assert!(f.memory_regions().next().is_some());
    assert!(f.chosen().is_some());
}

#[test]
fn edit_qemu_blob() {
    let mut t = Tree::from_blob(QEMU_VIRT).unwrap();
    let (ac, sc) = t.root.child_cells();
    {
        let ch = t.ensure("/chosen");
        // A `reg` under /chosen is read with /chosen's cells (default 2/1).
        ch.set_u32("#address-cells", ac);
        ch.set_u32("#size-cells", sc);
        ch.set_prop("ranges", &[]);
        ch.set_str("bootargs", "kbd=fr");
        ch.set_u64("linux,initrd-start", 0x5000_0000);
        ch.set_u64("linux,initrd-end", 0x5100_0000);
        let fb = ch.child_or_insert("framebuffer@60000000");
        fb.set_str("compatible", "simple-framebuffer");
        fb.set_prop("reg", &reg(ac, sc, &[(0x6000_0000, 1280 * 800 * 4)]));
        fb.set_u32("width", 1280);
        fb.set_u32("height", 800);
        fb.set_u32("stride", 1280 * 4);
        fb.set_str("format", "a8r8g8b8");
    }
    t.reservations.push((0x7000_0000, 0x10_0000));
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    assert_eq!(f.bootargs(), "kbd=fr");
    assert_eq!(f.initrd(), Some((0x5000_0000, 0x5100_0000)));
    let fb = f.find_compatible("simple-framebuffer").next().unwrap();
    assert_eq!(fb.reg().next(), Some((0x6000_0000, 1280 * 800 * 4)));
    assert_eq!(fb.prop_str("format"), Some("a8r8g8b8"));
    assert_eq!(f.mem_reservations().last(), Some((0x7000_0000, 0x10_0000)));
    // Untouched parts survive.
    assert_eq!(
        f.find_compatible("qemu,fw-cfg-mmio")
            .next()
            .unwrap()
            .reg()
            .next(),
        Some((0x0902_0000, 0x18))
    );
}

#[test]
fn node_helpers() {
    let mut n = TreeNode::new("x");
    n.set_u32("a", 1);
    n.set_u32("a", 2);
    assert_eq!(n.props.len(), 1);
    assert_eq!(n.prop_u32("a"), Some(2));
    assert!(n.remove_prop("a"));
    assert!(!n.remove_prop("a"));
    n.child_or_insert("c@1");
    n.child_or_insert("c@2");
    n.child_or_insert("c@1");
    assert_eq!(n.children.len(), 2);
    assert!(n.child("c").is_some());
    assert_eq!(n.remove_children("c"), 2);
    n.set_prop("compatible", b"a,b\0c,d\0");
    assert!(n.is_compatible("c,d") && !n.is_compatible("c"));
}

/// xorshift64*: deterministic pseudo-random bytes for the fuzz tests.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Walks everything the reader offers (the kernel's whole use of a blob).
fn exercise(data: &[u8]) {
    let Ok(f) = Fdt::new(data) else { return };
    let mut n = 0;
    for node in f.nodes() {
        n += 1;
        for p in node.props() {
            core::hint::black_box(p.value.len());
        }
        node.reg().take(64).for_each(|r| {
            core::hint::black_box(r);
        });
        node.interrupts().take(64).for_each(|r| {
            core::hint::black_box(r);
        });
        let _ = node.prop_strs("compatible").count();
        let _ = node.children().count();
        if n > 10_000 {
            break;
        }
    }
    let _ = f.bootargs();
    let _ = f.initrd();
    let _ = f.memory_regions().take(64).count();
    let _ = f.mem_reservations().take(64).count();
    let _ = f.reserved_memory().take(64).count();
    let _ = f.reserved_regions().take(64).count();
    for node in f.nodes().take(64) {
        core::hint::black_box(f.is_available(&node));
    }
    let _ = f.find_path("/chosen/framebuffer");
    if let Ok(t) = Tree::from_fdt(&f) {
        // Whatever parses writes back to something that parses to the same tree.
        let b = t.to_blob();
        assert_eq!(Tree::from_blob(&b).unwrap(), t);
    }
}

#[test]
fn hostile_blobs_never_panic() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let base = QEMU_VIRT.to_vec();
    for _ in 0..3000 {
        let mut d = base.clone();
        let flips = 1 + rng.next() % 8;
        for _ in 0..flips {
            let i = (rng.next() as usize) % d.len();
            d[i] = rng.next() as u8;
        }
        exercise(&d);
        // Truncated anywhere (header says longer than the data).
        let cut = (rng.next() as usize) % d.len();
        exercise(&d[..cut]);
    }
    // Header fields pointing out of bounds or overflowing.
    let mut d = base.clone();
    for (field, v) in [
        (2, u32::MAX),
        (3, u32::MAX - 3),
        (8, u32::MAX),
        (9, u32::MAX),
        (4, u32::MAX),
    ] {
        d[4 * field..4 * field + 4].copy_from_slice(&v.to_be_bytes());
        assert_eq!(Fdt::new(&d).err(), Some(DtbError::Truncated));
        d = base.clone();
    }
    assert_eq!(Fdt::new(&[0; 8]).err(), Some(DtbError::BadMagic));
    assert_eq!(Fdt::new(&base[..20]).err(), Some(DtbError::Truncated));
    // Deep nesting is refused by the tree and cut short by the reader.
    let mut deep = Tree::new();
    let mut n = &mut deep.root;
    for i in 0..40 {
        n = n.child_or_insert(if i % 2 == 0 { "a" } else { "b" });
    }
    let blob = deep.to_blob();
    assert_eq!(Tree::from_blob(&blob).err(), Some(DtbError::TooDeep));
    assert!(Fdt::new(&blob).unwrap().nodes().count() <= crate::MAX_DEPTH);
}

const LOCAL: u32 = 1;
const ARMCTRL: u32 = 2;

fn rpi3() -> Tree {
    let mut t = Tree::new();
    t.root.set_u32("#address-cells", 1);
    t.root.set_u32("#size-cells", 1);
    t.root.set_u32("interrupt-parent", ARMCTRL);
    let soc = t.ensure("/soc");
    soc.set_str("compatible", "simple-bus");
    soc.set_u32("#address-cells", 1);
    soc.set_u32("#size-cells", 1);
    soc.set_prop(
        "ranges",
        &cells(&[
            0x7e00_0000,
            0x3f00_0000,
            0x0100_0000,
            0x4000_0000,
            0x4000_0000,
            0x1000,
        ]),
    );
    let l = t.ensure("/soc/local_intc@40000000");
    l.set_str("compatible", "brcm,bcm2836-l1-intc");
    l.set_prop("reg", &cells(&[0x4000_0000, 0x100]));
    l.set_prop("interrupt-controller", &[]);
    l.set_u32("#interrupt-cells", 2);
    l.set_u32("interrupt-parent", LOCAL);
    l.set_u32("phandle", LOCAL);
    let a = t.ensure("/soc/interrupt-controller@7e00b200");
    a.set_str("compatible", "brcm,bcm2836-armctrl-ic");
    a.set_prop("reg", &cells(&[0x7e00_b200, 0x200]));
    a.set_prop("interrupt-controller", &[]);
    a.set_u32("#interrupt-cells", 2);
    a.set_u32("interrupt-parent", LOCAL);
    a.set_prop("interrupts", &cells(&[8, 4]));
    a.set_u32("phandle", ARMCTRL);
    let tm = t.ensure("/timer");
    tm.set_str("compatible", "arm,armv7-timer");
    tm.set_u32("interrupt-parent", LOCAL);
    tm.set_prop("interrupts", &cells(&[0, 4, 1, 4, 3, 4, 2, 4]));
    let s = t.ensure("/soc/serial@7e201000");
    s.set_prop("compatible", b"arm,pl011\0arm,primecell\0");
    s.set_prop("reg", &cells(&[0x7e20_1000, 0x200]));
    s.set_prop("interrupts", &cells(&[2, 25]));
    t
}

#[test]
fn rpi3_translation_and_irqs() {
    let blob = rpi3().to_blob();
    let f = Fdt::new(&blob).unwrap();
    let serial = f.find_compatible("arm,pl011").next().unwrap();
    assert_eq!(f.parent_of(&serial).unwrap().name(), "soc");
    assert!(f.parent_of(&f.root().unwrap()).is_none());
    assert_eq!(
        f.translate_reg(&serial).collect::<Vec<_>>(),
        [(0x3f20_1000, 0x200)]
    );
    let local = f.find_compatible("brcm,bcm2836-l1-intc").next().unwrap();
    assert_eq!(
        f.translate_reg(&local).collect::<Vec<_>>(),
        [(0x4000_0000, 0x100)]
    );
    let armctrl = f.find_compatible("brcm,bcm2836-armctrl-ic").next().unwrap();
    assert_eq!(
        f.translate_reg(&armctrl).collect::<Vec<_>>(),
        [(0x3f00_b200, 0x200)]
    );
    // Address outside every range.
    assert_eq!(f.translate(&serial, 0x7f00_0000), None);

    let p = f.interrupt_parent(&serial).unwrap();
    assert_eq!(p.name(), armctrl.name());
    let specs: Vec<_> = f.interrupt_specs(&serial).collect();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].cells(), [2, 25]);
    assert_eq!(specs[0].parent.unwrap().phandle(), Some(ARMCTRL));

    let timer = f.find_compatible("arm,armv7-timer").next().unwrap();
    let specs: Vec<_> = f.interrupt_specs(&timer).collect();
    assert_eq!(specs.len(), 4);
    for (i, s) in specs.iter().enumerate() {
        assert_eq!(s.cells(), [[0, 4], [1, 4], [3, 4], [2, 4]][i]);
        assert_eq!(s.parent.unwrap().phandle(), Some(LOCAL));
    }
    let specs: Vec<_> = f.interrupt_specs(&armctrl).collect();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].cells(), [8, 4]);
    assert_eq!(specs[0].parent.unwrap().phandle(), Some(LOCAL));
    // Self-referential controller terminates (one lookup, no chain walk).
    assert_eq!(f.interrupt_parent(&local).unwrap().phandle(), Some(LOCAL));
}

#[test]
fn qemu_virt_new_apis_match_old() {
    let f = Fdt::new(QEMU_VIRT).unwrap();
    let mut seen = 0;
    for n in f.nodes() {
        let old: Vec<_> = n.reg().collect();
        if n.depth() > 0 && f.parent_of(&n).unwrap().depth() == 0 {
            assert_eq!(f.translate_reg(&n).collect::<Vec<_>>(), old);
        }
        if n.prop("interrupts").is_some() && n.prop("interrupt-parent").is_none() {
            let specs: Vec<_> = f.interrupt_specs(&n).collect();
            let irqs: Vec<_> = n.interrupts().collect();
            assert_eq!(specs.len(), irqs.len());
            for (s, i) in specs.iter().zip(&irqs) {
                assert_eq!(s.cells().len(), 3);
                let id = match s.cells()[0] {
                    0 => s.cells()[1] + 32,
                    1 => s.cells()[1] + 16,
                    _ => s.cells()[1],
                };
                assert_eq!(id, i.intid);
                seen += 1;
            }
        }
    }
    assert!(seen > 0);
}

#[test]
fn irq_parent_loops_and_malformed() {
    // interrupt-parent cycle between two nodes terminates (single lookups only).
    let mut t = Tree::new();
    let a = t.ensure("/a");
    a.set_u32("phandle", 1);
    a.set_u32("interrupt-parent", 2);
    let b = t.ensure("/b");
    b.set_u32("phandle", 2);
    b.set_u32("interrupt-parent", 1);
    b.set_prop("interrupts", &cells(&[1, 2, 3, 4]));
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    let b = f.find_path("/b").unwrap();
    assert_eq!(f.interrupt_parent(&b).unwrap().name(), "a");
    // Parent a has no #interrupt-cells: default 3 -> one full entry, then truncated.
    assert_eq!(f.interrupt_specs(&b).count(), 1);

    // Dangling phandle: parent None, default 3 cells.
    let mut t = Tree::new();
    let n = t.ensure("/n");
    n.set_u32("interrupt-parent", 99);
    n.set_prop("interrupts", &cells(&[1, 2, 3]));
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    let n = f.find_path("/n").unwrap();
    assert!(f.interrupt_parent(&n).is_none());
    let s: Vec<_> = f.interrupt_specs(&n).collect();
    assert_eq!(s.len(), 1);
    assert!(s[0].parent.is_none());

    // Huge / zero #interrupt-cells yield nothing.
    for cnt in [0u32, 5, 0xffff_ffff] {
        let mut t = Tree::new();
        let c = t.ensure("/c");
        c.set_u32("phandle", 7);
        c.set_u32("#interrupt-cells", cnt);
        let d = t.ensure("/d");
        d.set_u32("interrupt-parent", 7);
        d.set_prop("interrupts", &cells(&[1, 2, 3, 4, 5, 6, 7, 8]));
        let blob = t.to_blob();
        let f = Fdt::new(&blob).unwrap();
        assert_eq!(f.interrupt_specs(&f.find_path("/d").unwrap()).count(), 0);
    }
}

#[test]
fn ranges_edge_cases() {
    let build = |ranges: Option<Vec<u8>>, soc_ac: u32| {
        let mut t = Tree::new();
        t.root.set_u32("#address-cells", 1);
        t.root.set_u32("#size-cells", 1);
        let soc = t.ensure("/soc");
        soc.set_u32("#address-cells", soc_ac);
        soc.set_u32("#size-cells", 1);
        if let Some(r) = ranges {
            soc.set_prop("ranges", &r);
        }
        let d = t.ensure("/soc/d@100");
        d.set_prop("reg", &cells(&[0x100, 0x10]));
        t.to_blob()
    };
    let run = |blob: &[u8]| {
        let f = Fdt::new(blob).unwrap();
        let d = f.find_path("/soc/d").unwrap();
        f.translate_reg(&d).collect::<Vec<_>>()
    };
    // Absent ranges: not translatable.
    assert!(run(&build(None, 1)).is_empty());
    // Empty ranges: identity.
    assert_eq!(run(&build(Some(Vec::new()), 1)), [(0x100, 0x10)]);
    // Truncated triplet: no match, no panic.
    assert!(run(&build(Some(cells(&[0x100, 0x2000])), 1)).is_empty());
    // Valid range plus truncated tail.
    assert_eq!(
        run(&build(Some(cells(&[0, 0x8000, 0x1000, 5])), 1)),
        [(0x8100, 0x10)]
    );
    // Too many address cells: untranslatable.
    assert!(run(&build(Some(cells(&[0, 0, 0, 0x8000, 0x1000])), 3)).is_empty());
}

#[test]
fn status_and_availability() {
    let mut t = Tree::new();
    let cases: [(&str, Option<&[u8]>, bool); 9] = [
        ("absent", None, true),
        ("okay", Some(&b"okay\0"[..]), true),
        ("ok", Some(&b"ok\0"[..]), true),
        ("disabled", Some(&b"disabled\0"[..]), false),
        ("reserved", Some(&b"reserved\0"[..]), false),
        ("fail", Some(&b"fail-sss\0"[..]), false),
        ("empty", Some(&b""[..]), false),
        ("unterminated", Some(&b"okay"[..]), false),
        ("bad-utf8", Some(&b"\xff\0"[..]), false),
    ];
    for (name, status, _) in cases {
        let n = t.ensure(&alloc::format!("/{name}"));
        n.set_str("compatible", "test,dev");
        if let Some(s) = status {
            n.set_prop("status", s);
        }
    }
    // A child that says "okay" under a disabled parent, and one under an available parent.
    let bus = t.ensure("/bus");
    bus.set_str("status", "disabled");
    bus.child_or_insert("dev").set_str("status", "okay");
    t.ensure("/okbus/dev").set_str("status", "okay");
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    for (name, _, want) in cases {
        let n = f.find_path(&alloc::format!("/{name}")).unwrap();
        assert_eq!(n.is_available(), want, "{name}");
        assert_eq!(f.is_available(&n), want, "{name}");
    }
    assert_eq!(f.find_compatible("test,dev").count(), cases.len());
    let names: Vec<_> = f.find_available("test,dev").map(|n| n.name()).collect();
    assert_eq!(names, ["absent", "okay", "ok"]);
    let child = f.find_path("/bus/dev").unwrap();
    assert!(child.is_available());
    assert!(!f.is_available(&child));
    assert!(f.is_available(&f.find_path("/okbus/dev").unwrap()));
    assert!(f.is_available(&f.root().unwrap()));
    // The QEMU tree: every node is available, as before.
    let q = Fdt::new(QEMU_VIRT).unwrap();
    assert!(q.nodes().all(|n| n.is_available() && q.is_available(&n)));
}

/// `/reserved-memory` as the Banana Pi M5's mainline tree has it (2/2 cells, empty `ranges`): the
/// secure monitor's RAM `no-map`, a plain region, and the CMA pool given only by `size`.
#[test]
fn reserved_regions_no_map() {
    let mut t = Tree::new();
    t.root.set_u32("#address-cells", 2);
    t.root.set_u32("#size-cells", 2);
    let rm = t.ensure("/reserved-memory");
    rm.set_u32("#address-cells", 2);
    rm.set_u32("#size-cells", 2);
    rm.set_prop("ranges", &[]);
    let sm = rm.child_or_insert("secmon@5000000");
    sm.set_prop("reg", &reg(2, 2, &[(0x0500_0000, 0x30_0000)]));
    sm.set_prop("no-map", &[]);
    let plain = rm.child_or_insert("ramoops@7000000");
    plain.set_prop("reg", &reg(2, 2, &[(0x0700_0000, 0x10_0000)]));
    let cma = rm.child_or_insert("linux,cma");
    cma.set_str("compatible", "shared-dma-pool");
    cma.set_prop("reusable", &[]);
    cma.set_prop("size", &cells(&[0, 0x1000_0000]));
    cma.set_prop("alignment", &cells(&[0, 0x40_0000]));
    cma.set_prop("linux,cma-default", &[]);
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    assert_eq!(
        f.reserved_regions().collect::<Vec<_>>(),
        [
            ReservedRegion {
                base: 0x0500_0000,
                size: 0x30_0000,
                no_map: true
            },
            ReservedRegion {
                base: 0x0700_0000,
                size: 0x10_0000,
                no_map: false
            },
        ]
    );
    assert_eq!(
        f.reserved_memory().collect::<Vec<_>>(),
        [(0x0500_0000, 0x30_0000), (0x0700_0000, 0x10_0000)]
    );
    // No /reserved-memory at all (QEMU): nothing.
    assert_eq!(Fdt::new(QEMU_VIRT).unwrap().reserved_regions().count(), 0);
}
