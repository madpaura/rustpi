//! What the machine is: the report behind `SYS_INFO` `info::HARDWARE` (the About app,
//! `/bin/hwinfo`).
//!
//! UTF-8 text, one `section.key=value` per line, each section once and in a fixed order
//! ([`SECTIONS`]: `board`, `cpu`, `memory`, `soc`, `firmware`, `display`, `storage`, `network`,
//! `wifi`, `bluetooth`, `usb`, `input`).
//! Two sources:
//! - facts drivers record when they find something ([`set`], [`remove_prefix`]): the monitor's
//!   name, the SD card, USB devices, the WiFi chip...;
//! - values read when the report is made: the device tree, the CPU's ID register, memory,
//!   the device registries and, on a Raspberry Pi, the firmware (mailbox: board revision and
//!   serial, firmware date, clocks, temperature, voltage, throttling).
//!
//! Values never contain a newline (replaced); keys are ASCII.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::drivers::bcm2835_mbox as mbox;
use crate::sync::SpinLock;

static FACTS: SpinLock<BTreeMap<String, String>> = SpinLock::new(BTreeMap::new());

/// Records a fact (`key` like `display.monitor`); replaces an earlier value.
pub fn set(key: &str, value: &str) {
    let v: String = value
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    FACTS.lock().insert(String::from(key), v);
}

/// Forgets every fact whose key starts with `prefix` (a device that went away).
pub fn remove_prefix(prefix: &str) {
    FACTS.lock().retain(|k, _| !k.starts_with(prefix));
}

fn line(out: &mut String, key: &str, value: impl core::fmt::Display) {
    let _ = writeln!(out, "{key}={value}");
}

/// One firmware property: `tag` with `req` as its request words, `n` answer words.
/// `info::POWER`: the firmware's throttled flags, the ARM clock and its range, the governor's
/// changes, the SoC temperature (zeros without a VideoCore).
pub fn power() -> vibe_abi::PowerInfo {
    let mut p = vibe_abi::PowerInfo::default();
    if !mbox::available() {
        return p;
    }
    if let Some(v) = mbox_query(0x0003_0046, &[0], 1) {
        p.throttled = v[0];
    }
    let clock = |tag: u32| mbox_query(tag, &[3], 2).map_or(0, |v| v[1] / 1_000_000);
    p.arm_mhz = clock(0x0003_0002);
    p.arm_min_mhz = clock(0x0003_0007);
    p.arm_max_mhz = clock(0x0003_0004);
    if let Some((_, n)) = crate::drivers::bcm2835_clk::governor_state() {
        p.clock_changes = n;
    }
    if let Some(v) = mbox_query(0x0003_0006, &[0], 2) {
        p.temp_mc = v[1] as i32;
    }
    p
}

fn mbox_query(tag: u32, req: &[u32], n: usize) -> Option<Vec<u32>> {
    if !mbox::available() {
        return None;
    }
    let mut buf = [0u32; 16];
    let mut words = [0u32; 8];
    let len = req.len().max(n);
    if len > words.len() {
        return None;
    }
    words[..req.len()].copy_from_slice(req);
    let used = mbox::build(&mut buf, &[(tag, &words[..len])]).ok()?;
    mbox::property(&mut buf[..used]).ok()?;
    let v = mbox::find(&buf[..used], tag)?;
    (v.len() >= n).then(|| v[..n].to_vec())
}

fn cpu_name(midr: u64) -> String {
    let implementer = (midr >> 24) & 0xff;
    let part = (midr >> 4) & 0xfff;
    let variant = (midr >> 20) & 0xf;
    let rev = midr & 0xf;
    let name = match (implementer, part) {
        (0x41, 0xd03) => "ARM Cortex-A53",
        (0x41, 0xd04) => "ARM Cortex-A35",
        (0x41, 0xd05) => "ARM Cortex-A55",
        (0x41, 0xd07) => "ARM Cortex-A57",
        (0x41, 0xd08) => "ARM Cortex-A72",
        (0x41, 0xd0b) => "ARM Cortex-A76",
        (0x41, 0xd0c) => "ARM Neoverse-N1",
        (0x41, 0xd40) => "ARM Neoverse-V1",
        (0x41, 0xd4f) => "ARM Neoverse-V2",
        (0x61, _) => "Apple",
        _ => "",
    };
    if name.is_empty() {
        format!("implementer {implementer:#x} part {part:#x} r{variant}p{rev}")
    } else {
        format!("{name} r{variant}p{rev}")
    }
}

/// The Raspberry Pi's new-style revision code (bit 23 set), decoded.
fn pi_revision(rev: u32, out: &mut String) {
    line(out, "board.revision_code", format_args!("{rev:#08x}"));
    if rev & (1 << 23) == 0 {
        return;
    }
    let ty = (rev >> 4) & 0xff;
    let model = match ty {
        0x00 => "A",
        0x01 => "B",
        0x02 => "A+",
        0x03 => "B+",
        0x04 => "2B",
        0x06 => "CM1",
        0x08 => "3B",
        0x09 => "Zero",
        0x0a => "CM3",
        0x0c => "Zero W",
        0x0d => "3B+",
        0x0e => "3A+",
        0x10 => "CM3+",
        0x11 => "4B",
        0x12 => "Zero 2 W",
        0x13 => "400",
        0x14 => "CM4",
        _ => "",
    };
    if !model.is_empty() {
        line(out, "board.type", format_args!("Raspberry Pi {model}"));
    }
    // What RustPi was tested on, and what it was only written for (same SoC, other radios and
    // Ethernet: docs/rpi3-b-plus.md).
    let support = match ty {
        0x08 => "supported",
        0x0d | 0x0e | 0x12 => "experimental (not tested on this board: please report)",
        _ => "not supported",
    };
    line(out, "board.support", support);
    line(out, "board.pcb_revision", format_args!("1.{}", rev & 0xf));
    let maker = match (rev >> 16) & 0xf {
        0 => "Sony UK",
        1 => "Egoman",
        2 | 4 => "Embest",
        3 => "Sony Japan",
        5 => "Stadium",
        _ => "",
    };
    if !maker.is_empty() {
        line(out, "board.manufacturer", maker);
    }
    let soc = match (rev >> 12) & 0xf {
        0 => "BCM2835",
        1 => "BCM2836",
        2 => "BCM2837",
        3 => "BCM2711",
        4 => "BCM2712",
        _ => "",
    };
    if !soc.is_empty() {
        line(out, "soc.name", soc);
    }
    let mem_mib = 256u32 << ((rev >> 20) & 0x7);
    line(out, "board.memory", format_args!("{mem_mib} MiB"));
}

/// The report (see the module docs).
pub fn report() -> String {
    let mut out = String::with_capacity(2048);
    let fdt = crate::dtb::get();
    let root = fdt.root();
    let model = root
        .as_ref()
        .and_then(|r| r.prop_str("model"))
        .unwrap_or("");
    let compat = root
        .as_ref()
        .and_then(|r| r.prop_str("compatible"))
        .unwrap_or("");
    let qemu = compat.contains("linux,dummy-virt") || model.contains("dummy-virt");
    line(
        &mut out,
        "board.model",
        if qemu {
            "QEMU virt (emulated)"
        } else if model.is_empty() {
            "unknown"
        } else {
            model
        },
    );
    if !compat.is_empty() {
        line(&mut out, "board.compatible", compat);
    }
    let fw = mbox::available();
    if fw {
        if let Some(v) = mbox_query(0x0001_0002, &[], 1) {
            pi_revision(v[0], &mut out);
        }
        if let Some(v) = mbox_query(0x0001_0004, &[], 2) {
            line(
                &mut out,
                "board.serial",
                format_args!("{:016x}", (v[1] as u64) << 32 | v[0] as u64),
            );
        }
    }
    // CPU
    line(&mut out, "cpu.model", cpu_name(crate::arch::cpu::midr()));
    line(&mut out, "cpu.cores", crate::percpu::online_count());
    line(&mut out, "cpu.architecture", "AArch64 (ARMv8-A)");
    line(
        &mut out,
        "cpu.features",
        crate::arch::cpu::isa_features(crate::arch::cpu::isar0()).join(" "),
    );
    line(
        &mut out,
        "cpu.timer",
        format_args!("{} MHz", crate::time::frequency() / 1_000_000),
    );
    if fw {
        // Clock 3: the ARM cores.
        if let Some(v) = mbox_query(0x0003_0002, &[3], 2) {
            line(
                &mut out,
                "cpu.clock",
                format_args!("{} MHz", v[1] / 1_000_000),
            );
        }
        if let Some(v) = mbox_query(0x0003_0004, &[3], 2) {
            line(
                &mut out,
                "cpu.clock_max",
                format_args!("{} MHz", v[1] / 1_000_000),
            );
        }
        if let Some((_, n)) = crate::drivers::bcm2835_clk::governor_state() {
            line(&mut out, "cpu.clock_policy", format_args!("on demand ({} changes since boot)", n));
        }
        if let Some(v) = mbox_query(0x0003_0002, &[4], 2) {
            line(
                &mut out,
                "soc.core_clock",
                format_args!("{} MHz", v[1] / 1_000_000),
            );
        }
    }
    // Memory
    let fs = crate::mm::frame::stats();
    line(
        &mut out,
        "memory.usable",
        format_args!("{} MiB", (fs.managed_pages * 4096) >> 20),
    );
    if fw {
        if let Some(v) = mbox_query(0x0001_0005, &[], 2) {
            line(&mut out, "memory.arm", format_args!("{} MiB", v[1] >> 20));
        }
        if let Some(v) = mbox_query(0x0001_0006, &[], 2) {
            line(&mut out, "memory.gpu", format_args!("{} MiB", v[1] >> 20));
        }
    }
    // SoC health (the firmware's sensors).
    if fw {
        if let Some(v) = mbox_query(0x0003_0006, &[0], 2) {
            line(
                &mut out,
                "soc.temperature",
                format_args!("{}.{} °C", v[1] / 1000, v[1] % 1000 / 100),
            );
        }
        if let Some(v) = mbox_query(0x0003_000a, &[0], 2) {
            line(
                &mut out,
                "soc.temperature_limit",
                format_args!("{} °C", v[1] / 1000),
            );
        }
        if let Some(v) = mbox_query(0x0003_0003, &[1], 2) {
            line(
                &mut out,
                "soc.core_voltage",
                format_args!("{}.{:03} V", v[1] / 1_000_000, v[1] % 1_000_000 / 1000),
            );
        }
        if let Some(v) = mbox_query(0x0003_0046, &[0], 1) {
            let t = v[0];
            let mut s = String::new();
            for (bit, what) in [
                (0, "under-voltage now"),
                (1, "frequency capped now"),
                (2, "throttled now"),
                (3, "temperature limit now"),
                (16, "under-voltage since boot"),
                (17, "frequency capped since boot"),
                (18, "throttled since boot"),
                (19, "temperature limit since boot"),
            ] {
                if t & (1 << bit) != 0 {
                    if !s.is_empty() {
                        s.push_str(", ");
                    }
                    s.push_str(what);
                }
            }
            line(
                &mut out,
                "soc.throttling",
                if s.is_empty() { "none" } else { &s },
            );
        }
        // The firmware's "revision" is its build time in Unix seconds.
        if let Some(v) = mbox_query(0x0000_0001, &[], 1) {
            let (y, mo, d, h, mi, _) = crate::drivers::rtc::civil(u64::from(v[0]));
            line(
                &mut out,
                "firmware.build_time",
                format_args!("{y}-{mo:02}-{d:02} {h:02}:{mi:02} UTC"),
            );
        }
        // Which GPU program the card booted (start.elf, start_x.elf...).
        if let Some(v) = mbox_query(0x0000_0002, &[], 1) {
            let variant = match v[0] {
                1 => "start.elf",
                2 => "start_x.elf",
                3 => "start_db.elf",
                4 => "start_cd.elf",
                _ => "",
            };
            if !variant.is_empty() {
                line(&mut out, "firmware.variant", variant);
            }
        }
    }
    // Display
    if let Some(d) = crate::drivers::display::get() {
        line(&mut out, "display.driver", d.name());
        let m = d.mode();
        line(
            &mut out,
            "display.mode",
            format_args!("{}x{}", m.width, m.height),
        );
    }
    // Storage
    for (i, b) in crate::drivers::block::devices().iter().enumerate() {
        let bytes = b.num_blocks() * b.block_size() as u64;
        line(
            &mut out,
            &format!("storage.{i}"),
            format_args!(
                "{}: {} MiB{}",
                b.name(),
                bytes >> 20,
                if b.read_only() { ", read-only" } else { "" }
            ),
        );
    }
    // Network
    for (i, d) in crate::drivers::net::list().iter().enumerate() {
        let m = d.mac();
        line(
            &mut out,
            &format!("network.{i}"),
            format_args!(
                "{} ({}): {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, link {}",
                d.name(),
                if d.wireless() { "WiFi" } else { "wired" },
                m[0],
                m[1],
                m[2],
                m[3],
                m[4],
                m[5],
                if d.link_up() { "up" } else { "down" }
            ),
        );
    }
    // Input
    for (i, d) in crate::drivers::input::devices().iter().enumerate() {
        use crate::drivers::input::DeviceKind;
        let kind = match d.kind {
            DeviceKind::Keyboard => "keyboard",
            DeviceKind::Mouse => "mouse",
            DeviceKind::Tablet => "tablet",
            DeviceKind::Other => "other",
        };
        line(
            &mut out,
            &format!("input.{i}"),
            format_args!("{kind}: {}", d.name),
        );
    }
    // Recorded facts, in section order (BTreeMap: sorted keys within a section).
    let facts = FACTS.lock().clone();
    for section in [
        "board.",
        "soc.",
        "firmware.",
        "display.",
        "storage.",
        "wifi.",
        "bluetooth.",
        "usb.",
    ] {
        for (k, v) in facts.iter().filter(|(k, _)| k.starts_with(section)) {
            line(&mut out, k, v);
        }
    }
    in_section_order(&out)
}

/// The report's sections, in order: lines are made where their source is (the board's SoC
/// comes with its revision code, recorded facts last), then grouped so each section appears
/// once.
const SECTIONS: [&str; 12] = [
    "board",
    "cpu",
    "memory",
    "soc",
    "firmware",
    "display",
    "storage",
    "network",
    "wifi",
    "bluetooth",
    "usb",
    "input",
];

/// `report` grouped by section (stable: lines keep their order within a section; an unknown
/// section goes last).
fn in_section_order(report: &str) -> String {
    let rank = |l: &str| {
        let s = l.split_once('.').map_or(l, |(s, _)| s);
        SECTIONS.iter().position(|&x| x == s).unwrap_or(SECTIONS.len())
    };
    let mut lines: Vec<&str> = report.lines().collect();
    lines.sort_by_key(|l| rank(l));
    let mut out = String::with_capacity(report.len());
    for l in lines {
        out.push_str(l);
        out.push('\n');
    }
    out
}
