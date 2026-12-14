//! Stall detection and the SoC watchdog (boot option `wdt=`, off by default).
//!
//! `wdt=SECONDS[,limit=SECONDS][,report=MS][,test=SECONDS]`:
//! * every online CPU arms a one-shot timer of its own every [`BEAT_MS`] and, in its callback
//!   (interrupt context, so it runs only while the CPU takes interrupts), records a heartbeat;
//! * each callback also looks at the other CPUs' heartbeats: while every online CPU's is younger
//!   than `report` (500 ms by default), it services the SoC watchdog (`drivers::meson_wdt`,
//!   armed for SECONDS, 1..=65). A CPU stuck with interrupts masked, in an interrupt handler or
//!   on a bus access that never completes stops its heartbeat, so the servicing stops and the
//!   board resets by itself SECONDS later;
//! * the first CPU that sees another's heartbeat older than `report` writes a **stall report**
//!   ([`report`]): for every online CPU, how old its heartbeat is, where it last masked
//!   interrupts with a lock or `IrqGuard` (file:line, how long ago), the interrupt it is
//!   handling (and since when), the thread it runs, and its last MMIO accesses (virtual and
//!   physical address, read or write). With the watchdog armed it goes straight to the UART
//!   (`console::urgent_write`): the stopped CPU may hold what the normal log path needs. A CPU
//!   that comes back is logged as such and the servicing resumes;
//! * `limit`: the servicing stops for good at that uptime (a bench run that is never told to
//!   reboot still ends); `test`: at that uptime the last CPU masks interrupts and spins forever,
//!   on purpose (the whole chain on a board: report, then the reset).
//!
//! Without a watchdog in the tree (QEMU, the Raspberry Pi) the option gives the reports only.
//!
//! # The black box
//! The same facts are also written, as they change, into two pages of the kernel image mapped
//! Normal non-cacheable ([`BlackBox`]): stores reach DRAM at once instead of sitting in a dirty
//! cache line. When the whole SoC hangs (no CPU left to report) and the watchdog resets it, DRAM
//! keeps its contents across the reset as far as the boot firmware leaves them alone, and U-Boot
//! can dump them (`md.q ADDR 0x226`, the address is logged at boot). The layout is versioned and
//! documented in `docs/bpi-m5-port.md`.
//!
//! # Cost
//! Off (the default): one load and branch of [`HOOKS`] where a lock or guard masks interrupts,
//! where it unmasks them, per interrupt taken and per MMIO access; the location of the lock
//! (`#[track_caller]`) is a constant argument of inlined code. On: the masking section stores
//! the counter and the location twice (per-CPU block and black box: uncached stores, posted), the
//! unmask one store, an interrupt four, an MMIO access three; and a timer interrupt per CPU every
//! [`BEAT_MS`]. The hooks and the lock locations make the kernel image about 76 KiB (4 %) larger;
//! what was seen on the board is in `docs/bpi-m5-port.md`.

use core::arch::asm;
use core::fmt::{self, Write};
use core::panic::Location;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::drivers::meson_wdt;
use crate::mm::{MapFlags, PAGE_SIZE, PhysAddr, kernel_space, vm};
use crate::percpu::{self, MAX_CPUS};
use crate::time::{self, Instant, timer};
use crate::{bootargs, info, warn};

/// Heartbeat period.
pub const BEAT_MS: u64 = 100;
/// A heartbeat older than this by default is a stall.
pub const REPORT_MS: u64 = 500;
/// MMIO accesses kept per CPU.
pub const MMIO_RING: usize = 16;
/// ioremap windows recorded (all of them on the boards: about 40).
pub const MAPS: usize = 64;

/// The hooks are live (detection on). Read by every lock, interrupt and MMIO access on every
/// CPU: alone in its cache line, so no write to a neighbour (a lock word) makes those reads miss.
#[repr(align(128))]
struct Hooks(AtomicBool);

static HOOKS: Hooks = Hooks(AtomicBool::new(false));

#[inline(always)]
pub fn hooks() -> bool {
    HOOKS.0.load(Ordering::Relaxed)
}

/// One CPU's live state (in its `PerCpu` block).
pub struct CpuWatch {
    beat: AtomicU64,
    mask_ticks: AtomicU64,
    mask_at: AtomicUsize,
    /// Interrupt being handled + 1 (0: none), since `irq_ticks`.
    irq: AtomicU32,
    irq_ticks: AtomicU64,
    /// Reported as stopped, when.
    reported: AtomicU64,
    mmio_n: AtomicUsize,
}

impl CpuWatch {
    pub const fn new() -> Self {
        CpuWatch {
            beat: AtomicU64::new(0),
            mask_ticks: AtomicU64::new(0),
            mask_at: AtomicUsize::new(0),
            irq: AtomicU32::new(0),
            irq_ticks: AtomicU64::new(0),
            reported: AtomicU64::new(0),
            mmio_n: AtomicUsize::new(0),
        }
    }
}

impl Default for CpuWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// The virtual counter without an ISB (as `sync::irqwatch`): a few instructions of drift, no
/// pipeline flush on the hot paths.
#[inline(always)]
fn counter() -> u64 {
    let v: u64;
    // SAFETY: reading CNTVCT_EL0 has no side effects (EL1 always may).
    unsafe { asm!("mrs {0}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

// ---- the black box -----------------------------------------------------------------------------

const BOX_MAGIC: u64 = u64::from_le_bytes(*b"RPSTALL1");
const BOX_VERSION: u64 = 1;

/// One CPU in the black box. All words little-endian `u64`.
#[repr(C)]
struct BoxCpu {
    /// Counter value of the last heartbeat.
    beat: u64,
    /// When a lock or guard last masked interrupts (counter), the source file of that lock as a
    /// kernel virtual address and length, and its line; `mask_line` 0: unmasked since.
    mask_ticks: u64,
    mask_file: u64,
    mask_file_len: u64,
    mask_line: u64,
    /// Interrupt being handled + 1 (0: none), since when (counter).
    irq: u64,
    irq_ticks: u64,
    /// The thread running at the last heartbeat (the one the timer interrupted).
    tid: u64,
    name: [u8; 24],
    /// MMIO accesses started so far; entry `n % MMIO_RING` is the next to be written. Each entry:
    /// virtual address | 1 for a write, counter value.
    mmio_n: u64,
    mmio: [[u64; 2]; MMIO_RING],
}

#[repr(C)]
struct BlackBox {
    magic: u64,
    version: u64,
    /// Counter frequency (Hz).
    freq: u64,
    /// The black box's own kernel virtual and physical address: the kernel image's offset
    /// (file names are virtual addresses in its read-only data).
    kernel_va: u64,
    kernel_pa: u64,
    /// ioremap windows: virtual address, physical address, size.
    maps_n: u64,
    maps: [[u64; 3]; MAPS],
    cpus: [BoxCpu; MAX_CPUS],
}

const BOX_PAGES: usize = core::mem::size_of::<BlackBox>().div_ceil(PAGE_SIZE);

#[repr(C, align(4096))]
struct BoxStorage(core::cell::UnsafeCell<[u8; BOX_PAGES * PAGE_SIZE]>);

// SAFETY: nothing reads or writes the storage through this static: only its address is taken
// (`map_box`), and every access goes through the uncached alias as volatile stores and loads of
// plain words (`bb!`).
unsafe impl Sync for BoxStorage {}

/// The black box's memory in the kernel image (zeroed `.bss`): never touched through this
/// cacheable mapping after [`map_box`] cleaned it out of the caches.
static BOX_STORAGE: BoxStorage =
    BoxStorage(core::cell::UnsafeCell::new([0; BOX_PAGES * PAGE_SIZE]));
/// The non-cacheable alias, 0 until mapped.
static BOX: AtomicUsize = AtomicUsize::new(0);
static BOX_PA: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn bbox() -> Option<*mut BlackBox> {
    let b = BOX.load(Ordering::Relaxed);
    (b != 0).then_some(b as *mut BlackBox)
}

/// Writes a field of the black box, volatile, if it is mapped: `bb!(value => place)`, the place
/// below `*box` (`cpus[i].beat`).
macro_rules! bb {
    ($v:expr => $($p:tt)+) => {
        if let Some(b) = bbox() {
            let v = $v;
            // SAFETY: `b` is the uncached alias of `BOX_STORAGE` (mapped read-write for the
            // kernel's lifetime, large enough for `BlackBox`, page aligned); only volatile
            // stores of plain words reach it, through this mapping only. Concurrent writers to
            // one word (the same CPU's slot from a migrated thread) can only garble a diagnostic.
            unsafe { addr_of_mut!((*b).$($p)+).write_volatile(v) }
        }
    };
}

/// Maps the black box non-cacheable and fills its header. Returns its physical address.
fn map_box() -> Option<u64> {
    let va = BOX_STORAGE.0.get() as usize;
    let len = BOX_PAGES * PAGE_SIZE;
    let pa = crate::mm::kernel_virt_to_phys(va);
    // No dirty line of the storage may be written back over the uncached stores later.
    crate::arch::cpu::dcache_clean_inval_poc(va, len);
    let alias = vm::vmap_reserve(len)?;
    kernel_space()
        .map(
            alias,
            PhysAddr::new(pa),
            len,
            MapFlags::RW | MapFlags::UNCACHED,
        )
        .ok()?;
    let b = alias.as_usize() as *mut BlackBox;
    // SAFETY: just mapped, `len` bytes of our own storage; nothing else uses it yet.
    unsafe {
        core::ptr::write_bytes(b as *mut u8, 0, len);
        addr_of_mut!((*b).version).write_volatile(BOX_VERSION);
        addr_of_mut!((*b).freq).write_volatile(time::frequency());
        addr_of_mut!((*b).kernel_va).write_volatile(va as u64);
        addr_of_mut!((*b).kernel_pa).write_volatile(pa as u64);
    }
    BOX.store(alias.as_usize(), Ordering::Release);
    // The maps known so far.
    let n = MAPS_N.load(Ordering::Acquire).min(MAPS);
    for (i, m) in MAPS_LIVE.iter().enumerate().take(n) {
        let e = [
            m[0].load(Ordering::Relaxed),
            m[1].load(Ordering::Relaxed),
            m[2].load(Ordering::Relaxed),
        ];
        bb!(e => maps[i]);
    }
    bb!(n as u64 => maps_n);
    // The magic last: a box with it is complete.
    bb!(BOX_MAGIC => magic);
    BOX_PA.store(pa as u64, Ordering::Release);
    Some(pa as u64)
}

static MAPS_LIVE: [[AtomicU64; 3]; MAPS] =
    [const { [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)] }; MAPS];
static MAPS_N: AtomicUsize = AtomicUsize::new(0);

/// An ioremap window (`mm::vm::ioremap`, always: a boot-time handful), for translating the MMIO
/// ring's virtual addresses after a reset.
pub fn note_ioremap(va: usize, pa: usize, size: usize) {
    let i = MAPS_N.fetch_add(1, Ordering::AcqRel);
    if i >= MAPS {
        return;
    }
    let e = [va as u64, pa as u64, size as u64];
    for (k, v) in e.iter().enumerate() {
        MAPS_LIVE[i][k].store(*v, Ordering::Relaxed);
    }
    bb!(e => maps[i]);
    bb!((i + 1) as u64 => maps_n);
}

// ---- hooks -------------------------------------------------------------------------------------

/// A lock or guard just masked interrupts (they were enabled) at `at`. Interrupts are masked:
/// this CPU is stable.
#[cold]
#[inline(never)]
pub fn masked(at: &'static Location<'static>) {
    let c = percpu::this();
    let t = counter();
    c.stall.mask_ticks.store(t, Ordering::Relaxed);
    c.stall
        .mask_at
        .store(at as *const Location<'static> as usize, Ordering::Relaxed);
    let i = c.id();
    bb!(t => cpus[i].mask_ticks);
    bb!(at.file().as_ptr() as u64 => cpus[i].mask_file);
    bb!(at.file().len() as u64 => cpus[i].mask_file_len);
    bb!(at.line() as u64 => cpus[i].mask_line);
}

/// The section that masked interrupts is about to enable them again (still masked).
#[cold]
#[inline(never)]
pub fn unmasked() {
    let c = percpu::this();
    c.stall.mask_at.store(0, Ordering::Relaxed);
    let i = c.id();
    bb!(0 => cpus[i].mask_line);
}

/// `irq::dispatch` took interrupt `intid` (`None`: the dispatch is over).
#[cold]
#[inline(never)]
pub fn irq(intid: Option<u32>) {
    let c = percpu::this();
    let v = intid.map_or(0, |i| i + 1);
    let t = counter();
    c.stall.irq.store(v, Ordering::Relaxed);
    c.stall.irq_ticks.store(t, Ordering::Relaxed);
    let i = c.id();
    bb!(v as u64 => cpus[i].irq);
    bb!(t => cpus[i].irq_ticks);
}

/// An MMIO access to virtual address `va` is about to be made. In preemptible code the CPU may
/// change under this: the entry then lands in another CPU's ring (a diagnostic, nothing more).
#[cold]
#[inline(never)]
pub fn mmio(va: usize, write: bool) {
    let c = percpu::this();
    let n = c.stall.mmio_n.fetch_add(1, Ordering::Relaxed);
    let i = c.id();
    bb!([va as u64 | write as u64, counter()] => cpus[i].mmio[n % MMIO_RING]);
    bb!((n + 1) as u64 => cpus[i].mmio_n);
}

// ---- configuration -----------------------------------------------------------------------------

/// The `wdt=` option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// Watchdog timeout.
    pub seconds: u32,
    /// Stop servicing at this uptime.
    pub limit_s: Option<u32>,
    pub report_ms: u64,
    /// Stall the last CPU on purpose at this uptime.
    pub test_s: Option<u32>,
}

impl Options {
    pub fn parse(v: &str) -> Result<Options, alloc::string::String> {
        let mut words = v.split(',');
        let seconds = words
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|s| (1..=65).contains(s))
            .ok_or_else(|| {
                alloc::format!(
                    "wdt: \"{}\": wdt=SECONDS (1..65)[,limit=S][,report=MS][,test=S]",
                    v
                )
            })?;
        let mut o = Options {
            seconds,
            limit_s: None,
            report_ms: REPORT_MS,
            test_s: None,
        };
        for w in words {
            let (k, val) = w.split_once('=').unwrap_or((w, ""));
            let n = val.parse::<u64>().ok();
            match (k, n) {
                ("limit", Some(n)) if n >= 1 && n <= u32::MAX as u64 => o.limit_s = Some(n as u32),
                ("report", Some(n)) if (2 * BEAT_MS..=60_000).contains(&n) => o.report_ms = n,
                ("test", Some(n)) if n >= 1 && n <= u32::MAX as u64 => o.test_s = Some(n as u32),
                _ => {
                    return Err(alloc::format!(
                        "wdt: unknown or bad word \"{}\" (limit=SECONDS, report={}..60000, test=SECONDS)",
                        w,
                        2 * BEAT_MS
                    ));
                }
            }
        }
        if o.report_ms >= o.seconds as u64 * 1000 {
            return Err(alloc::format!(
                "wdt: report={} ms is not shorter than the watchdog's {} s",
                o.report_ms,
                o.seconds
            ));
        }
        Ok(o)
    }
}

/// The running configuration: heartbeat period and report threshold in counter ticks.
static BEAT_TICKS: AtomicU64 = AtomicU64::new(0);
static REPORT_TICKS: AtomicU64 = AtomicU64::new(u64::MAX);
/// The servicing limit in nanoseconds since kernel entry (`Instant`'s base; the raw counter
/// started at power-on, seconds earlier on the boards), `u64::MAX` none.
static LIMIT_NS: AtomicU64 = AtomicU64::new(u64::MAX);
static LIMIT_LOGGED: AtomicBool = AtomicBool::new(false);
static WDT_SECONDS: AtomicU32 = AtomicU32::new(0);
/// Heartbeat timers carry the generation they belong to: a stop (the self-test) ends them.
static GEN: AtomicUsize = AtomicUsize::new(0);
/// Reports written (self-test).
static REPORTS: AtomicU64 = AtomicU64::new(0);

/// Late-init stage `stall` (after `smp`): reads `wdt=`, arms the watchdog, starts the beats.
pub fn init() {
    let Some(v) = bootargs::value("wdt") else {
        return;
    };
    let o = match Options::parse(v) {
        Ok(o) => o,
        Err(e) => {
            warn!("{}", e);
            return;
        }
    };
    let pa = map_box();
    let hw = match meson_wdt::start(o.seconds * 1000) {
        Ok(Some((wpa, ctrl))) => alloc::format!(
            "the SoC watchdog at {:#x} armed for {} s (CTRL {:#x}), serviced while every CPU is alive",
            wpa,
            o.seconds,
            ctrl
        ),
        Ok(None) => alloc::string::String::from("no SoC watchdog here: stall reports only"),
        Err(e) => alloc::format!("the SoC watchdog is not used ({}): stall reports only", e),
    };
    WDT_SECONDS.store(o.seconds, Ordering::Relaxed);
    if let Some(l) = o.limit_s {
        LIMIT_NS.store(l as u64 * 1_000_000_000, Ordering::Relaxed);
    }
    start(BEAT_MS, o.report_ms);
    info!(
        "wdt: {}; heartbeat every {} ms on {} CPUs, a stall reported after {} ms{}{}; black box at {}",
        hw,
        BEAT_MS,
        percpu::online_count(),
        o.report_ms,
        o.limit_s
            .map(|l| alloc::format!(", servicing ends at {} s of uptime", l))
            .unwrap_or_default(),
        o.test_s
            .map(|t| alloc::format!(", the last CPU stalls on purpose at {} s (wdt test)", t))
            .unwrap_or_default(),
        match pa {
            Some(pa) => alloc::format!(
                "{:#x} ({} bytes, uncached; after a reset: md.q {:#x} {:#x})",
                pa,
                core::mem::size_of::<BlackBox>(),
                pa,
                core::mem::size_of::<BlackBox>() / 8
            ),
            None => alloc::string::String::from("nowhere (could not be mapped)"),
        }
    );
    if let Some(t) = o.test_s {
        let last = percpu::online_cpus().map(|c| c.id()).max().unwrap_or(0);
        let deadline = Instant::from_nanos(t as u64 * 1_000_000_000);
        let _ = crate::sched::spawn_on(last, "wdt-test", move || {
            let now = Instant::now();
            if deadline > now {
                crate::sched::sleep(deadline.saturating_duration_since(now));
            }
            warn!("wdt test: this CPU masks interrupts and spins forever now");
            stall_forever();
        });
    }
}

#[inline(never)]
fn stall_forever() -> ! {
    let _g = crate::sync::IrqGuard::new();
    loop {
        core::hint::spin_loop();
    }
}

/// Starts detection on every online CPU (heartbeat `beat_ms`, report after `report_ms`).
fn start(beat_ms: u64, report_ms: u64) {
    BEAT_TICKS.store(time::ns_to_ticks(beat_ms * 1_000_000), Ordering::Relaxed);
    REPORT_TICKS.store(time::ns_to_ticks(report_ms * 1_000_000), Ordering::Relaxed);
    let era = GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let now = time::ticks();
    for c in percpu::online_cpus() {
        c.stall.beat.store(now, Ordering::Relaxed);
        c.stall.reported.store(0, Ordering::Relaxed);
    }
    HOOKS.0.store(true, Ordering::Release);
    for c in percpu::online_cpus() {
        let _ = crate::sched::spawn_on(c.id(), "wdt-arm", move || arm_here(era));
    }
}

/// Stops detection (the self-test): the heartbeats end at their next timer.
#[cfg(feature = "selftest")]
fn stop() {
    GEN.fetch_add(1, Ordering::AcqRel);
    HOOKS.0.store(false, Ordering::Release);
    REPORT_TICKS.store(u64::MAX, Ordering::Relaxed);
}

fn arm_here(era: usize) {
    let _g = crate::sync::IrqGuard::new();
    let deadline =
        Instant::from_nanos(time::now_ns() + time::ticks_to_ns(BEAT_TICKS.load(Ordering::Relaxed)));
    timer::add(deadline, timer::TimerAction::Call(beat, era));
}

/// A CPU's heartbeat (timer interrupt).
fn beat(era: usize) {
    if GEN.load(Ordering::Acquire) != era {
        return;
    }
    let c = percpu::this();
    let i = c.id();
    let now = time::ticks();
    c.stall.beat.store(now, Ordering::Relaxed);
    bb!(now => cpus[i].beat);
    if let Some((tid, name, _)) = crate::sched::peek_current(i) {
        bb!(tid => cpus[i].tid);
        bb!(name => cpus[i].name);
    }
    check(i, now);
    // `now` is the raw counter (since power-on); timers take instants since kernel entry.
    let next = Instant::now()
        + core::time::Duration::from_nanos(time::ticks_to_ns(BEAT_TICKS.load(Ordering::Relaxed)));
    timer::add(next, timer::TimerAction::Call(beat, era));
}

fn check(me: usize, now: u64) {
    let report = REPORT_TICKS.load(Ordering::Relaxed);
    let mut alive = true;
    for c in percpu::online_cpus() {
        let age = now.saturating_sub(c.stall.beat.load(Ordering::Relaxed));
        let reported = c.stall.reported.load(Ordering::Relaxed);
        if age > report {
            alive = false;
            if c.id() != me
                && reported == 0
                && c.stall
                    .reported
                    .compare_exchange(0, now, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                self::report(me, c.id(), now);
            }
        } else if reported != 0
            && c.stall
                .reported
                .compare_exchange(reported, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            out(format_args!(
                "stall: cpu{} is alive again ({} ms after it was reported)",
                c.id(),
                ms(now.saturating_sub(reported))
            ));
        }
    }
    if !alive {
        return;
    }
    if time::now_ns() >= LIMIT_NS.load(Ordering::Relaxed) {
        if meson_wdt::armed() && !LIMIT_LOGGED.swap(true, Ordering::AcqRel) {
            out(format_args!(
                "wdt: the servicing limit is reached: the watchdog resets the board within {} s",
                WDT_SECONDS.load(Ordering::Relaxed)
            ));
        }
        return;
    }
    meson_wdt::service();
}

fn ms(ticks: u64) -> u64 {
    time::ticks_to_ns(ticks) / 1_000_000
}

/// One report line: straight to the UART when the watchdog will reset the board, else the log.
fn out(args: fmt::Arguments) {
    if meson_wdt::armed() {
        crate::console::urgent_write(format_args!(
            "[{:>4}.{:06} W{}] {}\n",
            time::now_ns() / 1_000_000_000,
            time::now_ns() / 1000 % 1_000_000,
            percpu::id(),
            args
        ));
    } else {
        warn!("{}", args);
    }
}

/// The physical address `va` maps to in the kernel's tables (no lock: the `AT` instruction).
fn translate(va: usize) -> Option<u64> {
    let par: u64;
    // SAFETY: an address translation query: no memory access, only PAR_EL1 changes (which
    // nothing else in the kernel uses); interrupts are masked here (timer interrupt).
    unsafe {
        asm!("at s1e1r, {0}", "isb", "mrs {1}, par_el1", in(reg) va, out(reg) par, options(nostack, preserves_flags));
    }
    (par & 1 == 0).then_some((par & 0x0000_FFFF_FFFF_F000) | (va as u64 & 0xFFF))
}

/// A thread name as printable ASCII.
struct Name([u8; 24], usize);

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &b in &self.0[..self.1.min(24)] {
            f.write_char(if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                '?'
            })?;
        }
        Ok(())
    }
}

/// The stall report: `stuck` stopped, seen by `me` (interrupt context).
fn report(me: usize, stuck: usize, now: u64) {
    REPORTS.fetch_add(1, Ordering::Relaxed);
    let report_ms = ms(REPORT_TICKS.load(Ordering::Relaxed));
    out(format_args!(
        "stall: cpu{} stopped: no heartbeat for more than {} ms (seen by cpu{}); the state of every CPU follows",
        stuck, report_ms, me
    ));
    for c in percpu::online_cpus() {
        describe(c, now, stuck);
    }
    if meson_wdt::armed() {
        out(format_args!(
            "stall: the watchdog is not serviced while cpu{} stays stopped: the board resets within {} s (count now {} ms); black box at {:#x}",
            stuck,
            WDT_SECONDS.load(Ordering::Relaxed),
            meson_wdt::count_ms().unwrap_or(0),
            BOX_PA.load(Ordering::Relaxed)
        ));
    } else {
        out(format_args!(
            "stall: no watchdog to reset the machine: it goes on as it can"
        ));
    }
}

fn describe(c: &percpu::PerCpu, now: u64, stuck: usize) {
    let w = &c.stall;
    let i = c.id();
    let beat = ms(now.saturating_sub(w.beat.load(Ordering::Relaxed)));
    let state = if i == stuck {
        "STOPPED"
    } else if beat > ms(REPORT_TICKS.load(Ordering::Relaxed)) {
        "stopped too"
    } else {
        "alive"
    };
    let at = w.mask_at.load(Ordering::Relaxed);
    let mut mask = Line::new();
    if at == 0 {
        let _ = write!(mask, "no lock or guard holds interrupts masked");
    } else {
        // SAFETY: only `masked` stores here, the address of a `'static` `Location`.
        let l = unsafe { &*(at as *const Location<'static>) };
        let _ = write!(
            mask,
            "interrupts masked {} ms ago at {}:{}",
            ms(now.saturating_sub(w.mask_ticks.load(Ordering::Relaxed))),
            l.file(),
            l.line()
        );
    }
    let mut irq = Line::new();
    match w.irq.load(Ordering::Relaxed) {
        0 => {
            let _ = write!(irq, "not in an interrupt");
        }
        n => {
            let _ = write!(
                irq,
                "in interrupt {} for {} ms",
                n - 1,
                ms(now.saturating_sub(w.irq_ticks.load(Ordering::Relaxed)))
            );
        }
    }
    let mut thread = Line::new();
    match crate::sched::peek_current(i) {
        Some((tid, name, len)) => {
            let _ = write!(thread, "thread '{}' (tid {})", Name(name, len), tid);
        }
        None => {
            let _ = write!(thread, "no thread");
        }
    }

    out(format_args!(
        "stall: cpu{} {}: heartbeat {} ms ago; {}; {}; {}",
        i,
        state,
        beat,
        mask.as_str(),
        irq.as_str(),
        thread.as_str()
    ));
    // The last MMIO accesses, latest first.
    let Some(b) = bbox() else { return };
    let n = w.mmio_n.load(Ordering::Relaxed);
    let mut line = Line::new();
    for k in 0..n.min(6) {
        let slot = (n - 1 - k) % MMIO_RING;
        // SAFETY: as in `bb!`: a volatile read of our own uncached storage.
        let [a, t] = unsafe { addr_of_mut!((*b).cpus[i].mmio[slot]).read_volatile() };
        let va = (a & !3) as usize;
        let _ = write!(
            line,
            " {} {:#x}",
            if a & 1 != 0 { 'w' } else { 'r' },
            translate(va).unwrap_or(va as u64)
        );
        let _ = write!(
            line,
            " ({} us ago);",
            time::ticks_to_ns(now.saturating_sub(t)) / 1000
        );
    }
    if n > 0 {
        out(format_args!(
            "stall: cpu{} last MMIO (physical, latest first):{}",
            i,
            line.as_str()
        ));
    }
}

/// A line formatted on the stack (interrupt context: no allocation).
struct Line {
    buf: [u8; 320],
    len: usize,
}

impl Line {
    fn new() -> Line {
        Line {
            buf: [0; 320],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("?")
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Cut at a character boundary when full.
        let room = self.buf.len() - self.len;
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use core::time::Duration;

    use super::*;

    crate::ktest!(
        fn stall_options() {
            let o = Options::parse("10").unwrap();
            assert_eq!(
                o,
                Options {
                    seconds: 10,
                    limit_s: None,
                    report_ms: REPORT_MS,
                    test_s: None
                }
            );
            let o = Options::parse("30,limit=900,report=250,test=40").unwrap();
            assert_eq!(
                (o.seconds, o.limit_s, o.report_ms, o.test_s),
                (30, Some(900), 250, Some(40))
            );
            for bad in [
                "",
                "0",
                "66",
                "x",
                "10,",
                "10,limit=0",
                "10,report=100",
                "10,report=10000",
                "10,foo=1",
                "10,test",
                "10,pc",
            ] {
                assert!(Options::parse(bad).is_err(), "{:?} accepted", bad);
            }
        }
    );

    crate::ktest!(
        fn stall_report_names_the_cpu_that_stopped() {
            if percpu::online_count() < 2 || hooks() {
                crate::kprint!("    skipped (one CPU, or wdt= on)\n");
                return;
            }
            let victim = percpu::online_cpus().map(|c| c.id()).max().unwrap_or(1);
            let reports = REPORTS.load(Ordering::Relaxed);
            if bbox().is_none() {
                assert!(map_box().is_some(), "the black box cannot be mapped");
            }
            start(20, 300);
            crate::sync::irqwatch::pause(true);
            // The victim masks interrupts with a guard (its mark is this file) and spins.
            let h = crate::sched::spawn_on(victim, "stall-victim", || {
                let _g = crate::sync::IrqGuard::new();
                let end = time::now_ns() + 900_000_000;
                while time::now_ns() < end {
                    core::hint::spin_loop();
                }
            })
            .expect("spawn the victim");
            h.join();
            crate::sync::irqwatch::pause(false);
            // The others see it come back at their next heartbeats.
            crate::sched::sleep(Duration::from_millis(200));
            stop();
            assert!(
                REPORTS.load(Ordering::Relaxed) > reports,
                "no stall report for cpu{}",
                victim
            );
            let log = crate::console::log_snapshot();
            let log = core::str::from_utf8(&log).unwrap_or("");
            let tail = &log[log
                .rfind("stall: cpu")
                .map_or(0, |p| p.saturating_sub(4000))..];
            let stopped = alloc::format!("stall: cpu{} stopped", victim);
            let state = alloc::format!("stall: cpu{} STOPPED", victim);
            let again = alloc::format!("stall: cpu{} is alive again", victim);
            for want in [
                stopped.as_str(),
                state.as_str(),
                "stall.rs:",
                "stall-victim",
                "last MMIO (physical",
                again.as_str(),
            ] {
                assert!(
                    tail.contains(want),
                    "the report lacks {:?}:\n{}",
                    want,
                    tail
                );
            }
        }
    );
}
