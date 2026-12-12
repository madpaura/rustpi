//! `cargo xtask rpi3-jtag CMD`: a Raspberry Pi 3 on the bench, through JTAG (OpenOCD driving an
//! FT232H, `xtask/jtag/rpi3-ft232h.cfg`, wiring documented there).
//!
//! The board boots a JTAG card (`cargo xtask rpi3-sd OUT --jtag`): the firmware enables the JTAG
//! pins, loads the device tree and `system.img`, and parks core 0 in `jtagstub.img` (see
//! [`rpi3::jtag_stub`]). `boot` then resets the board (PM watchdog, written over JTAG), waits
//! for the parked core, loads the freshly built kernel into RAM, enters it with `x0` = the
//! firmware's device tree, and prints the kernel log — read over JTAG from the kernel's
//! `VIBEOS_LOG` history, so no serial cable is needed. No SD card write per iteration.
//!
//! Every step is one short OpenOCD run (`init`, commands, `shutdown`); a core halted by one run
//! stays halted for the next.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::progress::{Bar, Steps};
use crate::rpi3;

/// `boot` loads files in windows of this size (one `load_image` each), so the progress bar
/// moves: OpenOCD reports nothing while one command runs.
const LOAD_CHUNK: u64 = 512 << 10;

const HELP: &str = "\
usage: cargo xtask rpi3-jtag CMD [options]

  probe            scan the JTAG chain and show each core's state (halts nothing)
  reset            reset the board through the PM watchdog (the firmware boots the SD card again)
  boot             build, reset, wait for core 0 in the JTAG stub, load and start the kernel,
                   then print its log (needs the JTAG card: cargo xtask rpi3-sd OUT --jtag)
  log              print the kernel log history (core 0 is halted for the read, then resumed)
  peek ADDR[:N]..  read N (default 1) 32-bit words at each physical address (device registers),
                   e.g. `peek 0x3f980014 0x3f980500:6`; core 0 is halted for the reads and always
                   resumed (a failed read cannot leave it halted with its MMU off)
  gdb [ARGS..]     OpenOCD's GDB server + gdb-multiarch with the kernel's symbols; ARGS are
                   passed to gdb (e.g. -batch -ex bt -ex 'info registers'); the cores are
                   resumed when gdb exits

options:
  --release        the release kernel
  --no-reset       boot: the board is already parked in the stub
  --cmdline ARGS   boot: more kernel command line. By default boot replaces the card's cmdline.txt
                   with `hosttz=<this PC's UTC offset>` (the desktop's default timezone) plus
                   ARGS, patched into the firmware's device tree in RAM (it must fit there)
  --card-cmdline   boot: keep the card's cmdline.txt instead
  --screencast     boot: build with the compositor's debug capture server (cargo xtask capture)
  --remote-input   boot: --screencast plus mouse and keyboard from the network (cargo xtask
                   input; no authentication: anyone reaching port 7070 controls the desktop)
  --system         boot: also load this build's system.img over JTAG in place of the card's
                   (into the firmware's initrd area, which it must fit; ~45 s for 11 MiB)
  --follow SECS    boot/log: keep printing new log lines for SECS seconds (default: boot 30, log 0)
  --speed KHZ      JTAG clock (default 4000)
  --cfg FILE       OpenOCD config (default xtask/jtag/rpi3-ft232h.cfg)

The kernel command line is the card's cmdline.txt (the firmware puts it in the device tree).
";

const PM_PASSWORD: u32 = 0x5a00_0000;

/// The board: OpenOCD's target names, where the peripherals are, what xtask builds for it.
#[derive(Clone)]
struct Soc {
    /// OpenOCD's chip name (`bcm2837.cpu0`...).
    chip: &'static str,
    /// CPU physical address of the peripherals (bus 0x7e000000).
    periph: u64,
    /// `--board` for the build.
    board: &'static str,
    /// Default OpenOCD config, under `xtask/jtag`.
    cfg: &'static str,
    /// The JTAG stub: where it keeps the device tree address and its magic, and its wait loop.
    stub_dtb_slot: u64,
    stub_magic_addr: u64,
    stub_loop: core::ops::Range<u64>,
    /// Default JTAG clock, kHz (`--speed`).
    speed: u32,
}

/// Raspberry Pi 3 (BCM2837).
const RPI3: Soc = Soc {
    chip: "bcm2837",
    periph: 0x3f00_0000,
    board: "rpi3",
    cfg: "rpi3-ft232h.cfg",
    stub_dtb_slot: rpi3::STUB_DTB_SLOT,
    stub_magic_addr: rpi3::STUB_MAGIC_ADDR,
    stub_loop: rpi3::STUB_LOOP,
    speed: 4000,
};
/// Raspberry Pi 4 (BCM2711; peripherals in the "low peripheral" mode the firmware leaves).
const RPI4: Soc = Soc {
    chip: "bcm2711",
    periph: 0xfe00_0000,
    board: "rpi4",
    cfg: "rpi4-ft232h.cfg",
    stub_dtb_slot: crate::rpi4::STUB_DTB_SLOT,
    stub_magic_addr: crate::rpi4::STUB_MAGIC_ADDR,
    stub_loop: crate::rpi4::STUB_LOOP,
    // The bench Pi 4's flying leads give DAP errors (sticky ACK) at 4 MHz; 1 MHz is clean.
    speed: 1000,
};

impl Soc {
    /// PM watchdog registers (bus 0x7e10001c / 0x7e100024).
    fn pm_rstc(&self) -> u64 {
        self.periph + 0x10_001c
    }
    fn pm_wdog(&self) -> u64 {
        self.periph + 0x10_0024
    }
    /// `bcm2837.cpuN`.
    fn cpu(&self, n: u32) -> String {
        format!("{}.cpu{n}", self.chip)
    }
    /// All four cores, for a Tcl `foreach`.
    fn cpus(&self) -> String {
        (0..4).map(|n| self.cpu(n)).collect::<Vec<_>>().join(" ")
    }
}

struct Opts {
    release: bool,
    no_reset: bool,
    /// boot: also load this build's system.img in place of the card's.
    system: bool,
    /// boot: more kernel command line (after `hosttz=`).
    cmdline: Option<String>,
    /// boot: keep the card's cmdline.txt (the firmware's bootargs) instead.
    card_cmdline: bool,
    follow: Option<u64>,
    speed: u32,
    cfg: PathBuf,
    soc: Soc,
}

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    main_board(args, RPI3)
}

/// `rpi4-jtag`: the same commands on a Raspberry Pi 4.
pub fn main_rpi4(args: &[String]) -> Result<ExitCode, String> {
    main_board(args, RPI4)
}

fn main_board(args: &[String], soc: Soc) -> Result<ExitCode, String> {
    let Some(cmd) = args.first() else {
        print!("{HELP}");
        return Ok(ExitCode::FAILURE);
    };
    let mut o = Opts {
        release: false,
        no_reset: false,
        system: false,
        cmdline: None,
        card_cmdline: false,
        follow: None,
        speed: soc.speed,
        cfg: crate::root().join("xtask/jtag").join(soc.cfg),
        soc,
    };
    let mut rest = Vec::new();
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--release" => o.release = true,
            "--no-reset" => o.no_reset = true,
            "--system" => o.system = true,
            "--screencast" => {
                crate::userland::SCREENCAST.store(true, std::sync::atomic::Ordering::Relaxed)
            }
            "--remote-input" => {
                crate::userland::SCREENCAST.store(true, std::sync::atomic::Ordering::Relaxed);
                crate::userland::REMOTE_INPUT.store(true, std::sync::atomic::Ordering::Relaxed)
            }
            "--cmdline" => o.cmdline = Some(val("--cmdline")?),
            "--card-cmdline" => o.card_cmdline = true,
            "--follow" => o.follow = Some(val("--follow")?.parse().map_err(|_| "bad --follow")?),
            "--speed" => o.speed = val("--speed")?.parse().map_err(|_| "bad --speed")?,
            "--cfg" => o.cfg = PathBuf::from(val("--cfg")?),
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            _ => rest.push(a.clone()),
        }
    }
    match cmd.as_str() {
        "probe" => probe(&o),
        "reset" => reset(&o).map(|_| ExitCode::SUCCESS),
        "boot" => boot(&o),
        "log" => log(&o),
        "peek" => peek(&o, &rest),
        "gdb" => gdb(&o, &rest),
        "card" if o.soc.board == "rpi4" => card(&o, &rest),
        _ => {
            print!("{HELP}");
            Err(format!("unknown rpi3-jtag command {cmd}"))
        }
    }
}

/// `rpi4-jtag card DIR`: the JTAG stub's files for a Raspberry Pi OS card, into DIR (its
/// mounted boot partition); then `DIR/vibeos-card.sh DIR jtag` makes the stub the next boot.
fn card(o: &Opts, rest: &[String]) -> Result<ExitCode, String> {
    let [dir] = rest else {
        return Err("card needs the card's boot partition: rpi4-jtag card /media/$USER/bootfs".into());
    };
    let dir = PathBuf::from(dir);
    if !dir.join("start4.elf").is_file() {
        return Err(format!("{}: no start4.elf: not a Raspberry Pi 4 boot partition", dir.display()));
    }
    let mut flags = vec!["--board".to_string(), o.soc.board.to_string()];
    if o.release {
        flags.push("--release".into());
    }
    crate::build(&crate::parse(&flags)?)?;
    let system = crate::userland::image_path(&crate::root(), o.release);
    let cmdline = o.cmdline.clone().unwrap_or_else(|| "deftheme=dark wallpaper=rustpi".into());
    crate::rpi4::write_jtag_card(&dir, &system, &cmdline)?;
    eprintln!(
        "xtask: JTAG stub files written to {d}; next boot the stub: sh {d}/vibeos-card.sh {d} jtag",
        d = dir.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// Runs OpenOCD with `cmds` between `init` and `shutdown`; returns everything it printed.
fn openocd(o: &Opts, cmds: &[String], timeout: Duration) -> Result<String, String> {
    openocd_lines(o, cmds, timeout, |_| {})
}

/// [`openocd`], calling `line` with each output line (stdout and stderr) as it arrives.
fn openocd_lines(
    o: &Opts,
    cmds: &[String],
    timeout: Duration,
    mut line: impl FnMut(&str),
) -> Result<String, String> {
    let mut c = Command::new("openocd");
    c.arg("-f")
        .arg(&o.cfg)
        .arg("-c")
        .arg(format!("adapter speed {}", o.speed))
        .args([
            "-c",
            "gdb_port disabled",
            "-c",
            "tcl_port disabled",
            "-c",
            "telnet_port disabled",
        ])
        .args(["-c", "init"]);
    for cmd in cmds {
        c.arg("-c").arg(cmd);
    }
    c.args(["-c", "shutdown"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| format!("openocd: {e}"))?;
    let (tx, rx) = mpsc::channel::<String>();
    fn reader(
        r: impl Read + Send + 'static,
        tx: mpsc::Sender<String>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for l in BufReader::new(r).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        })
    }
    let readers = [
        reader(child.stdout.take().ok_or("openocd: no stdout")?, tx.clone()),
        reader(child.stderr.take().ok_or("openocd: no stderr")?, tx),
    ];
    let deadline = Instant::now() + timeout;
    let mut s = String::new();
    let mut take = |l: String, s: &mut String| {
        line(&l);
        s.push_str(&l);
        s.push('\n');
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(l) => take(l, &mut s),
            // Both readers ended: the process closed its output.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
    }
    let _ = child.wait();
    for r in readers {
        let _ = r.join();
    }
    while let Ok(l) = rx.try_recv() {
        take(l, &mut s);
    }
    Ok(s)
}

/// `load_image` commands for `file` (`len` bytes) at `addr`, one window of [`LOAD_CHUNK`] each,
/// each followed by `echo LOADED=<bytes so far>` (counting from `before`).
fn load_chunks(file: &Path, addr: u64, len: u64, before: u64, cmds: &mut Vec<String>) {
    let mut off = 0;
    while off < len {
        let n = LOAD_CHUNK.min(len - off);
        cmds.push(format!(
            "load_image {} {addr:#x} bin {:#x} {n:#x}",
            file.display(),
            addr + off
        ));
        off += n;
        cmds.push(format!("echo LOADED={}", before + off));
    }
}

/// The value after `KEY=` on a line OpenOCD echoed.
fn field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    let k = format!("{key}=");
    out.lines()
        .find_map(|l| l.trim().strip_prefix(k.as_str()))
        .map(str::trim)
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

/// The TCL list `read_memory` returns, as numbers.
fn words(s: &str) -> Vec<u64> {
    s.split_whitespace().filter_map(hex).collect()
}

fn probe(o: &Opts) -> Result<ExitCode, String> {
    let out = openocd(
        o,
        &[
            "scan_chain".into(),
            format!("foreach t {{{}}} {{ targets $t; poll; echo \"STATE $t=[$t curstate]\" }}", o.soc.cpus()),
        ],
        Duration::from_secs(20),
    )?;
    let found = out.contains("tap/device found");
    for l in out.lines() {
        if l.contains("tap/device found") || l.starts_with("STATE ") || l.contains("Error") {
            println!("{}", l.trim_start_matches("STATE "));
        }
    }
    if !found {
        return Err(
            "no JTAG device answered: check the wiring, power, and enable_jtag_gpio=1".into(),
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn reset(o: &Opts) -> Result<(), String> {
    // Halted, so nothing on the board races the write; `phys`: whatever runs may have its MMU on.
    let out = openocd(
        o,
        &[
            format!("targets {}", o.soc.cpu(0)),
            "halt".into(),
            format!("set rstc [lindex [read_memory {:#x} 32 1 phys] 0]", o.soc.pm_rstc()),
            format!("write_memory {:#x} 32 [expr {{{PM_PASSWORD:#x} | 10}}] phys", o.soc.pm_wdog()),
            "echo RESET=armed".into(),
            // The board resets during this write, so the debugger usually sees it fail.
            format!(
                "catch {{write_memory {:#x} 32 [expr {{{PM_PASSWORD:#x} | ($rstc & 0xffffffcf) | 0x20}}] phys}}",
                o.soc.pm_rstc()
            ),
            "catch resume".into(),
        ],
        Duration::from_secs(20),
    )?;
    if field(&out, "RESET") != Some("armed") {
        return Err(format!("reset failed:\n{}", tail(&out, 15)));
    }
    eprintln!("xtask: board reset through the watchdog");
    Ok(())
}

/// Halts core 0 and returns (pc, device tree address) if it is parked in the JTAG stub. A core
/// that is anywhere else (Raspberry Pi OS booted from the card, say) is resumed at once,
/// untouched: only its PC is read. Never `phys` reads here: OpenOCD turns the MMU off for them
/// and restores it only if the same session resumes the core. The stub runs with the MMU off,
/// so plain reads are physical there anyway.
fn parked(o: &Opts) -> Result<Option<(u64, u64)>, String> {
    let (lo, hi) = (o.soc.stub_loop.start, o.soc.stub_loop.end);
    let out = openocd(
        o,
        &[
            format!("targets {}", o.soc.cpu(0)),
            "halt".into(),
            "set pc [lindex [reg pc] 2]".into(),
            "echo PC=$pc".into(),
            format!(
                "if {{$pc >= {lo:#x} && $pc < {hi:#x}}} {{ echo MAGIC=[read_memory {:#x} 8 8]; echo SLOT=[read_memory {:#x} 32 2] }} else {{ resume; echo RESUMED=yes }}",
                o.soc.stub_magic_addr,
                o.soc.stub_dtb_slot
            ),
        ],
        Duration::from_secs(15),
    )?;
    let pc_val = field(&out, "PC").and_then(hex);
    if field(&out, "RESUMED") == Some("yes") {
        return Err(format!(
            "core 0 is not parked in the JTAG stub (pc {:#x}; resumed, left as it was): is the \
             JTAG card active? (cargo xtask rpi3-sd OUT --jtag)",
            pc_val.unwrap_or(0)
        ));
    }
    let Some(pc) = field(&out, "PC").and_then(hex) else {
        return Ok(None); // JTAG not up yet (firmware still booting)
    };
    let magic: Vec<u8> = field(&out, "MAGIC")
        .map(words)
        .unwrap_or_default()
        .iter()
        .map(|&b| b as u8)
        .collect();
    let dtb = field(&out, "SLOT")
        .map(words)
        .and_then(|w| u64s(&w).first().copied());
    if magic != rpi3::STUB_MAGIC || !o.soc.stub_loop.contains(&pc) {
        return Err(format!(
            "core 0 is in the stub's loop (pc {pc:#x}) but the stub's magic is not there"
        ));
    }
    // Only RAM below 1 GiB is plausible: reading anywhere else from a debugger can fault, and a
    // fault in Debug state moves the core's resume address to its exception vector.
    if let Some(d) = dtb
        && (d == 0 || d >= 1 << 30)
    {
        return Err(format!(
            "the stub recorded an implausible device tree address {d:#x}"
        ));
    }
    Ok(dtb.map(|d| (pc, d)))
}

fn wait_parked(o: &Opts) -> Result<u64, String> {
    let t0 = Instant::now();
    loop {
        match parked(o)? {
            Some((_, dtb)) => {
                eprintln!(
                    "xtask: core 0 parked in the stub after {:.1} s, device tree at {dtb:#x}",
                    t0.elapsed().as_secs_f64()
                );
                return Ok(dtb);
            }
            None if t0.elapsed() > Duration::from_secs(40) => {
                return Err("core 0 never reached the JTAG stub (40 s)".into());
            }
            None => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Reads `len` bytes at `addr` through core 0 in one OpenOCD session, with `dump_image` into a
/// file (an echoed `read_memory` list is cut at a few KiB). Virtual addresses: through the core's
/// own translation and caches (in the stub the MMU is off, so they are physical). Core 0 is
/// left halted unless `resume`.
fn read_block(o: &Opts, addr: u64, len: usize, resume: bool) -> Result<Vec<u8>, String> {
    let dir = crate::root().join("target").join("vibeos").join("jtag");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("read-{}.bin", std::process::id()));
    let _ = std::fs::write(&file, b"");
    let mut cmds = vec![
        format!("targets {}", o.soc.cpu(0)),
        "halt".into(),
        format!("dump_image {} {addr:#x} {len:#x}", file.display()),
    ];
    if resume {
        cmds.push("resume".into());
    }
    let t = Duration::from_secs(30 + (len / 4096) as u64);
    let out = openocd(o, &cmds, t)?;
    let v = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    if v.len() != len {
        return Err(format!(
            "reading {addr:#x}: {} of {len} bytes came back:\n{}",
            v.len(),
            tail(&out, 6)
        ));
    }
    Ok(v)
}

/// Pairs of 32-bit words (low first) as 64-bit values. OpenOCD's 64-bit-wide `read_memory`
/// returns wrong upper halves on the BCM2837: every read here is 32 bits wide.
fn u64s(w: &[u64]) -> Vec<u64> {
    w.as_chunks::<2>()
        .0
        .iter()
        .map(|[lo, hi]| (lo & 0xffff_ffff) | hi << 32)
        .collect()
}

/// Checks that the kernel at [`rpi3::JTAG_KERNEL_ADDR`] overlaps nothing the firmware placed.
/// What `boot` needs from the firmware's device tree.
struct Layout {
    /// The firmware's initrd (`system.img`) area.
    initrd: Option<(u64, u64)>,
    /// Address and cell count of the `linux,initrd-end` value, to patch for a new system.img.
    initrd_end: Option<(u64, usize)>,
    /// Address and length (NUL included) of the `bootargs` value, to patch for `--cmdline`.
    bootargs: Option<(u64, usize)>,
    /// How far the initrd may end: the end of the RAM region holding it, short of any
    /// reservation, the device tree and the kernel above its start (a system.img a little
    /// larger than the card's then still loads over JTAG).
    initrd_limit: Option<u64>,
}

fn check_layout(o: &Opts, dtb_addr: u64, kernel_len: u64) -> Result<Layout, String> {
    let head = read_block(o, dtb_addr, 40, false)?;
    if head[..4] != [0xd0, 0x0d, 0xfe, 0xed] {
        return Err(format!("no device tree at {dtb_addr:#x}"));
    }
    let total = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if !(40..=1 << 20).contains(&total) {
        return Err(format!("implausible device tree size {total}"));
    }
    let t0 = Instant::now();
    let blob = read_block(o, dtb_addr, total, false)?;
    eprintln!(
        "xtask: read the {total}-byte device tree in {:.1} s",
        t0.elapsed().as_secs_f64()
    );
    let fdt = vibe_fdt::Fdt::new(&blob).map_err(|e| format!("firmware device tree: {e:?}"))?;
    let k = rpi3::JTAG_KERNEL_ADDR..rpi3::JTAG_KERNEL_ADDR + kernel_len;
    let overlaps = |s: u64, e: u64| s < k.end && k.start < e;
    if overlaps(dtb_addr, dtb_addr + total as u64) {
        return Err(format!(
            "the device tree at {dtb_addr:#x} overlaps the kernel at {:#x}",
            k.start
        ));
    }
    if let Some((s, e)) = fdt.initrd()
        && overlaps(s, e)
    {
        return Err(format!(
            "system.img at {s:#x}..{e:#x} overlaps the kernel at {:#x}",
            k.start
        ));
    }
    for (s, l) in fdt.mem_reservations() {
        if overlaps(s, s + l) {
            return Err(format!("reserved memory {s:#x}+{l:#x} overlaps the kernel"));
        }
    }
    let model = fdt.root().and_then(|r| r.prop_str("model")).unwrap_or("?");
    eprintln!(
        "xtask: firmware device tree: \"{model}\", {total} bytes, initrd {:x?}, bootargs \"{}\"",
        fdt.initrd(),
        fdt.bootargs()
    );
    let initrd_end = fdt
        .chosen()
        .and_then(|c| c.prop("linux,initrd-end"))
        .filter(|v| v.len() == 4 || v.len() == 8)
        .map(|v| {
            let off = v.as_ptr() as usize - blob.as_ptr() as usize;
            (dtb_addr + off as u64, v.len() / 4)
        });
    let bootargs = fdt
        .chosen()
        .and_then(|c| c.prop("bootargs"))
        .filter(|v| !v.is_empty())
        .map(|v| {
            let off = v.as_ptr() as usize - blob.as_ptr() as usize;
            (dtb_addr + off as u64, v.len())
        });
    let initrd_limit = fdt.initrd().and_then(|(s, _)| {
        let (b, l) = fdt.memory_regions().find(|&(b, l)| s >= b && s < b + l)?;
        let mut limit = b + l;
        let above = fdt
            .mem_reservations()
            .chain(fdt.reserved_memory())
            .chain([(dtb_addr, total as u64), (k.start, k.end - k.start)]);
        for (rs, _) in above {
            if rs >= s {
                limit = limit.min(rs);
            }
        }
        Some(limit)
    });
    Ok(Layout {
        initrd: fdt.initrd(),
        initrd_end,
        bootargs,
        initrd_limit,
    })
}

fn boot(o: &Opts) -> Result<ExitCode, String> {
    let mut steps = Steps::new(if o.no_reset { 4 } else { 5 });
    let mut flags = vec!["--board".to_string(), o.soc.board.to_string()];
    if o.release {
        flags.push("--release".into());
    }
    steps.next(&format!(
        "Building the kernel{} ({})",
        if o.system {
            ", the programs and the system image"
        } else {
            ""
        },
        if o.release { "release" } else { "dev" }
    ));
    let kernel = crate::build(&crate::parse(&flags)?)?;
    let image = std::fs::read(&kernel).map_err(|e| format!("{}: {e}", kernel.display()))?;
    // Linux arm64 Image header: image_size (`.bss` included) at offset 16.
    let size = image
        .get(16..24)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .filter(|&s| s >= image.len() as u64)
        .ok_or("kernel.bin has no arm64 Image header")?;
    steps.done(&format!("built: kernel {} KiB", image.len() / 1024));
    if !o.no_reset {
        steps.next("Resetting the board");
        reset(o)?;
        std::thread::sleep(Duration::from_secs(2));
    }
    steps.next("Waiting for core 0 in the JTAG stub (the firmware boots the card)");
    let dtb = wait_parked(o)?;
    let layout = check_layout(o, dtb, size)?;
    let mut cmds: Vec<String> = vec![format!("targets {}", o.soc.cpu(0)), "halt".into()];
    let mut loaded = image.len();
    if o.system {
        let sys = crate::userland::image_path(&crate::root(), o.release);
        let len = std::fs::metadata(&sys)
            .map_err(|e| format!("{}: {e}", sys.display()))?
            .len();
        let (Some((start, end)), Some((at, cells))) = (layout.initrd, layout.initrd_end) else {
            return Err("--system: the firmware's device tree has no initrd to replace".into());
        };
        // A little larger than the card's system.img: it extends into the free RAM above the
        // area (at most 8 MiB more), and the device tree's initrd end says so.
        let room = layout.initrd_limit.map_or(end, |l| l.min(end + (8 << 20))) - start;
        if len > room {
            return Err(format!(
                "--system: {} ({len} bytes) does not fit the card's {}-byte initrd area \
                 (nor the free RAM above it); put it on the card",
                sys.display(),
                end - start
            ));
        }
        if len > end - start {
            eprintln!(
                "xtask: system.img is {} KiB larger than the card's: it extends above the area",
                (len - (end - start)).div_ceil(1024)
            );
        }
        let new_end = start + len;
        let bytes: Vec<u8> = if cells == 2 {
            new_end.to_be_bytes().to_vec()
        } else {
            (new_end as u32).to_be_bytes().to_vec()
        };
        let list: Vec<String> = bytes.iter().map(|b| format!("{b:#x}")).collect();
        load_chunks(&sys, start, len, 0, &mut cmds);
        cmds.push(format!("write_memory {at:#x} 8 {{{}}}", list.join(" ")));
        eprintln!(
            "xtask: loading {} ({} KiB) at {start:#x}, initrd end -> {new_end:#x}",
            sys.display(),
            len / 1024
        );
        loaded += len as usize;
    }
    // The command line: this PC's timezone as the desktop's default (`hosttz=`, below the
    // user's own setting, as for QEMU runs), then `--cmdline`. The card's cmdline.txt is not
    // used (unless `--card-cmdline`).
    let cmdline = (!o.card_cmdline).then(|| {
        let mut c = crate::host_utc_offset()
            .map(|m| format!("hosttz={m} "))
            .unwrap_or_default();
        c.push_str(crate::rpi3::DEFAULT_CMDLINE);
        if let Some(extra) = o.cmdline.as_deref().filter(|s| !s.is_empty()) {
            if !c.is_empty() {
                c.push(' ');
            }
            c.push_str(extra);
        }
        c
    });
    if let Some(args) = &cmdline {
        let Some((at, len)) = layout.bootargs else {
            return Err("--cmdline: the firmware's device tree has no bootargs to replace".into());
        };
        if args.len() + 1 > len {
            return Err(format!(
                "--cmdline: {} bytes do not fit the firmware's {}-byte bootargs",
                args.len(),
                len - 1
            ));
        }
        // Same length as before (the tree's layout must not move): pad with spaces, then NUL.
        let mut bytes = args.as_bytes().to_vec();
        bytes.resize(len - 1, b' ');
        bytes.push(0);
        for (i, piece) in bytes.chunks(64).enumerate() {
            let list: Vec<String> = piece.iter().map(|b| format!("{b:#x}")).collect();
            cmds.push(format!(
                "write_memory {:#x} 8 {{{}}}",
                at + (i * 64) as u64,
                list.join(" ")
            ));
        }
        eprintln!("xtask: kernel command line: \"{args}\"");
    }
    let before = (loaded - image.len()) as u64;
    load_chunks(
        &kernel,
        rpi3::JTAG_KERNEL_ADDR,
        image.len() as u64,
        before,
        &mut cmds,
    );
    steps.next(&format!(
        "Loading over JTAG: {}kernel ({} KiB)",
        if o.system { "system image + " } else { "" },
        loaded / 1024
    ));
    let t0 = Instant::now();
    let mut bar = Bar::new(loaded as u64);
    let mut downloaded = 0u64;
    let out = openocd_lines(
        o,
        &[
            cmds,
            vec![
                format!("reg x0 {dtb:#x}"),
                "reg x1 0".into(),
                "reg x2 0".into(),
                "reg x3 0".into(),
                format!("reg pc {:#x}", rpi3::JTAG_KERNEL_ADDR),
                "echo STARTED=yes".into(),
                "resume".into(),
            ],
        ]
        .concat(),
        Duration::from_secs(600),
        |l| {
            if let Some(v) = l
                .strip_prefix("LOADED=")
                .and_then(|v| v.trim().parse().ok())
            {
                bar.set(v);
            }
            // "downloaded 524288 bytes in 2.211s (231.6 KiB/s)"
            if let Some(n) = l
                .strip_prefix("downloaded ")
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
            {
                downloaded += n;
            }
        },
    )?;
    bar.finish();
    if field(&out, "STARTED") != Some("yes") {
        return Err(format!("loading the kernel failed:\n{}", tail(&out, 20)));
    }
    // The windows must add up to the files: a wrong split would start a half-loaded kernel.
    if downloaded != loaded as u64 {
        return Err(format!(
            "OpenOCD reported {downloaded} bytes downloaded, the files have {loaded}: not \
             trusting this load (the kernel was started anyway; boot again)"
        ));
    }
    let secs = t0.elapsed().as_secs_f64();
    steps.done(&format!(
        "kernel loaded at {:#x} and started ({} KiB in {:.1} s, {:.0} KiB/s)",
        rpi3::JTAG_KERNEL_ADDR,
        loaded / 1024,
        secs,
        loaded as f64 / 1024.0 / secs
    ));
    let follow = o.follow.unwrap_or(30);
    steps.next(&format!(
        "Kernel log for {follow} s (total so far {:.0} s)",
        steps.elapsed_secs()
    ));
    follow_log(o, follow)
}

/// The kernel ELF matching `o.release`, and (VA of `VIBEOS_LOG`).
fn log_symbol(o: &Opts) -> Result<(PathBuf, u64), String> {
    let elf = crate::root()
        .join("target")
        .join(crate::KERNEL_TARGET)
        .join(if o.release { "release" } else { "debug" })
        .join("vibe-kernel");
    let bytes = std::fs::read(&elf).map_err(|e| format!("{}: {e}", elf.display()))?;
    let va = elf_symbol(&bytes, "VIBEOS_LOG").ok_or("no VIBEOS_LOG symbol in the kernel")?;
    Ok((elf, va))
}

/// Header of `VIBEOS_LOG`: magic, bytes written so far.
const LOG_HEADER: usize = 16;
const LOG_SIZE: u64 = 64 * 1024;

/// Reads `len` bytes of *kernel* memory at virtual `va` while the kernel runs: through the first
/// core found halted at EL1 (a core in a user program cannot reach kernel addresses; idle cores
/// sit in the kernel's idle loop), with its own translation and caches (a physical read would
/// miss what is still in the data cache). Every core touched is resumed.
fn read_kernel(o: &Opts, va: u64, len: usize) -> Result<Vec<u8>, String> {
    let dir = crate::root().join("target").join("vibeos").join("jtag");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(format!("kread-{}.bin", std::process::id()));
    let _ = std::fs::write(&file, b"");
    let script = format!(
        "set got 0; foreach t {{{cpus}}} {{ \
           if {{$got}} break; targets $t; if {{[catch halt]}} continue; \
           if {{([lindex [reg cpsr] 2] & 0xc) == 4 && ![catch {{dump_image {} {va:#x} {len:#x}}}]}} {{ set got 1; echo \"KREAD $t\" }}; \
           catch resume }}",
        file.display(),
        cpus = o.soc.cpus()
    );
    let out = openocd(o, &[script], Duration::from_secs(30 + (len / 4096) as u64))?;
    let v = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    if !out.contains("KREAD ") || v.len() != len {
        return Err(format!(
            "no core at EL1 could read {va:#x} ({} of {len} bytes):\n{}",
            v.len(),
            tail(&out, 6)
        ));
    }
    Ok(v)
}

fn read_log(o: &Opts, va: u64, from: u64) -> Result<(u64, Vec<u8>), String> {
    let head = read_kernel(o, va, LOG_HEADER)?;
    let magic = u64::from_le_bytes(head[..8].try_into().unwrap());
    let written = u64::from_le_bytes(head[8..16].try_into().unwrap());
    if magic != u64::from_le_bytes(*b"VIBELOG1") {
        return Err(format!("no kernel log at {va:#x} (is the kernel running?)"));
    }
    let start = from.max(written.saturating_sub(LOG_SIZE));
    let mut data = Vec::new();
    let mut pos = start;
    while pos < written {
        let off = pos % LOG_SIZE;
        let n = (written - pos).min(LOG_SIZE - off).min(16 * 1024);
        data.extend(read_kernel(o, va + LOG_HEADER as u64 + off, n as usize)?);
        pos += n;
    }
    Ok((written, data))
}

fn follow_log(o: &Opts, secs: u64) -> Result<ExitCode, String> {
    let (_, va) = log_symbol(o)?;
    let end = Instant::now() + Duration::from_secs(secs);
    let mut seen = 0;
    loop {
        match read_log(o, va, seen) {
            Ok((written, data)) => {
                print!("{}", String::from_utf8_lossy(&data));
                seen = written;
            }
            Err(e) if seen == 0 => eprintln!("xtask: {}", e.lines().next().unwrap_or("")),
            Err(e) => return Err(e),
        }
        if Instant::now() >= end {
            return Ok(ExitCode::SUCCESS);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn log(o: &Opts) -> Result<ExitCode, String> {
    follow_log(o, o.follow.unwrap_or(0))
}

/// Physical reads through core 0. `phys` makes OpenOCD turn the core's MMU off for the access;
/// it is turned back on only when the same session resumes the core, so every read is wrapped
/// in `catch` (an error must not abort the command list) and the session always resumes.
fn peek(o: &Opts, args: &[String]) -> Result<ExitCode, String> {
    if args.is_empty() {
        return Err("peek needs addresses: peek 0x3f980014 0x3f980500:6".into());
    }
    let mut cmds = vec![format!("targets {}", o.soc.cpu(0)), "halt".into()];
    for a in args {
        let (addr, n) = match a.split_once(':') {
            Some((a, n)) => (
                a,
                n.parse::<u32>().map_err(|_| format!("bad count in {a}"))?,
            ),
            None => (a.as_str(), 1),
        };
        let addr = hex(addr).ok_or(format!("bad address {addr}"))?;
        cmds.push(format!(
            "if {{[catch {{set v [read_memory {addr:#x} 32 {n} phys]}} e]}} {{echo \"PEEK {addr:#x}: error $e\"}} else {{echo \"PEEK {addr:#x}: $v\"}}"
        ));
    }
    cmds.push("catch resume".into());
    cmds.push("echo PEEK resumed".into());
    let out = openocd(o, &cmds, Duration::from_secs(30))?;
    let mut any = false;
    for l in out.lines().filter_map(|l| l.strip_prefix("PEEK ")) {
        println!("{l}");
        any = true;
    }
    if !any {
        return Err(format!("no answer:\n{}", tail(&out, 10)));
    }
    Ok(ExitCode::SUCCESS)
}

fn gdb(o: &Opts, args: &[String]) -> Result<ExitCode, String> {
    let (elf, _) = log_symbol(o)?;
    let mut server = Command::new("openocd")
        .arg("-f")
        .arg(&o.cfg)
        .arg("-c")
        .arg(format!("adapter speed {}", o.speed))
        .args(["-c", "init", "-c", &format!("targets {}", o.soc.cpu(0))])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("openocd: {e}"))?;
    std::thread::sleep(Duration::from_secs(2));
    let st = Command::new("gdb-multiarch")
        .arg("-q")
        .arg(&elf)
        .args([
            "-ex",
            "set pagination off",
            "-ex",
            "target extended-remote :3333",
        ])
        .args(args)
        .status();
    let _ = server.kill();
    let _ = server.wait();
    // gdb leaves the cores as it last saw them: halted, when it attached and quit (a `-batch`
    // run does). Put them back to work, so a quick look does not freeze the board.
    // A new OpenOCD session does not know yet that a core is halted, and refuses a bare
    // `resume` ("target not halted"): `halt` first makes the state known (a running core
    // stops for an instant), as `peek` does.
    let mut resume: Vec<String> = (0..4)
        .flat_map(|c| [format!("targets {}", o.soc.cpu(c)), "catch halt".into(), "catch resume".into()])
        .collect();
    resume.extend((0..4).map(|c| format!("echo \"STATE cpu{c} [{} curstate]\"", o.soc.cpu(c))));
    match openocd(o, &resume, Duration::from_secs(20)) {
        Ok(out) if out.lines().any(|l| l.starts_with("STATE") && l.ends_with("halted")) => {
            eprintln!("xtask: gdb: a core is still halted after resuming:\n{}", tail(&out, 4));
        }
        Ok(_) => {}
        Err(e) => eprintln!("xtask: gdb: could not resume the cores: {e}"),
    }
    match st {
        Ok(s) if s.success() => Ok(ExitCode::SUCCESS),
        Ok(_) => Ok(ExitCode::FAILURE),
        Err(e) => Err(format!("gdb-multiarch: {e}")),
    }
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Value of symbol `name` in an ELF64 little-endian file (`.symtab`), if present.
pub fn elf_symbol(elf: &[u8], name: &str) -> Option<u64> {
    let u16_at = |o: usize| elf.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |o: usize| {
        elf.get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let u64_at = |o: usize| {
        elf.get(o..o + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    if elf.get(..5)? != b"\x7fELF\x02" {
        return None;
    }
    let shoff = u64_at(0x28)? as usize;
    let shentsize = u16_at(0x3a)? as usize;
    let shnum = u16_at(0x3c)? as usize;
    let section = |i: usize| shoff.checked_add(i.checked_mul(shentsize)?);
    for i in 0..shnum {
        let sh = section(i)?;
        if u32_at(sh + 4)? != 2 {
            continue; // not SHT_SYMTAB
        }
        let (off, size) = (u64_at(sh + 0x18)? as usize, u64_at(sh + 0x20)? as usize);
        let strtab = section(u32_at(sh + 0x28)? as usize)?;
        let str_off = u64_at(strtab + 0x18)? as usize;
        for s in (off..off.checked_add(size)?).step_by(24) {
            let n = str_off.checked_add(u32_at(s)? as usize)?;
            let rest = elf.get(n..)?;
            let end = rest.iter().position(|&b| b == 0)?;
            if &rest[..end] == name.as_bytes() {
                return u64_at(s + 8);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(field("x\nPC=0x80010\n", "PC"), Some("0x80010"));
        assert_eq!(words("0x56 0x49 zz 0x10"), [0x56, 0x49, 0x10]);
        assert_eq!(elf_symbol(b"not an elf", "x"), None);
        assert_eq!(
            u64s(&[0x2e4e_a400, 0, 0x1, 0x2]),
            [0x2e4e_a400, 0x2_0000_0001]
        );
    }

    #[test]
    fn finds_kernel_log_symbol_in_own_binary() {
        // Any ELF with a symtab will do: the test binary itself has `main`.
        let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(elf_symbol(&me, "main").is_some());
        assert_eq!(elf_symbol(&me, "no-such-symbol-anywhere"), None);
    }
}
