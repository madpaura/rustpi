//! compositor: the vibeOS desktop. A thin, single-threaded glue around [`vibe_wm::Engine`]
//! (window management, decorations, shell, compositing — all pure library code): it owns the
//! display, the input queue and the client connections, and feeds the engine events and time.
//!
//! # Event loop
//! One `wait_many` over: the input queue, the `"compositor"` service listener, one timer,
//! `PRESENT_DONE` while a present is in flight, and every client channel (`READABLE` while
//! the client is under its budgets, `WRITABLE` while its outbox is non-empty, `PEER_CLOSED`).
//! Each iteration drains input, reads a bounded number of messages per client, accepts new
//! clients, advances the engine's timers, renders + presents a frame if one is due and none is
//! in flight, then flushes client events, host actions and cursor changes. Idle = blocked in
//! `wait_many` with the timer at the engine's next deadline (the clock's next minute) or, while
//! the panel is visible, the next status sample (every [`STATUS_PERIOD_MS`]).
//!
//! # Frames
//! Damage-only: the engine returns the region it composited; exactly those rectangles are
//! presented. Nothing is drawn while a present is in flight (the host may still be reading
//! the framebuffer). Frames are paced by the engine (`frame_interval_ms`), and the timer is
//! armed early by the measured host timer lateness (macOS coalesces QEMU timers), so frames
//! land on the 60 Hz grid instead of drifting to ~40 fps.
//!
//! On a display whose presents complete at a vertical sync (`FLAG_VSYNC`: the Banana Pi's VPU,
//! which has no hardware cursor, so the pointer is in the frame) a frame started right after a
//! completion would be shown a whole period later. There a due frame is held back to
//! `next vsync - budget` ("late latching", [`vibe_wm::pacing`]: the phase from the last
//! completion seen, the period from `refresh_mhz` and the completions, the budget from the
//! measured cost of recent frames and the damage known beforehand, including the last
//! present's, which the next present copies into the other buffer again; widened at once by a
//! missed sync); the loop blocks in `wait_many` meanwhile, with the timer at that instant (on
//! the same advanced clock as every other deadline) and the engine's tick deadlines only
//! (`Engine::tick_deadline`: its frame deadline is "now" while a frame is due; while a present
//! is in flight only `PRESENT_DONE` wakes it for a frame). Heavy frames (an animation, damage
//! over 1/[`HEAVY_FRACTION`] of the screen, or a budget of a period or more) and the first
//! frame after a pause (no completion in the last 0.5 s) start at once, as elsewhere; the
//! engine's frame grid is 8 ms there, so it never holds a frame past its start.
//! `nolatch` turns the holding off; `perf` logs pointer latency (flip completion minus the
//! newest pointer event the frame shows), the frame rate while the pointer moves and missed
//! vertical syncs; `perfpointer` moves the pointer itself to measure them ([`probe`]).
//!
//! # Boot options and rights
//! See [`options::Options`]; init passes the kernel command line as arguments. Startup
//! handles (from init): the display, the input queue and — for power off / reboot from the
//! shell menu — a duplicate of the root resource.

#![no_std]
#![no_main]

extern crate alloc;

mod animplanes;
mod clients;
mod input;
mod mirror;
mod options;
mod prefs;
mod probe;
mod videodraw;
mod wallload;
#[cfg(feature = "screencast")]
mod screencast;

use alloc::boxed::Box;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, Font, Size};
use vibe_proto::Request;
use vibe_rt::abi::{WaitItem, limits, obj, signals};
use vibe_rt::display::{self, Display, Framebuffer};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::input::{InputEvent, InputQueue};
use vibe_rt::process::{self, Command};
use vibe_rt::service::{self, Listener};
use vibe_rt::sysinfo::{self, Timer};
use vibe_rt::time::Instant;
use vibe_rt::{Error, Handle, println};
use vibe_wm::pacing::{Completion, Pacer, Start};
use vibe_wm::{Config, Engine, HostAction, Status};

use clients::{Buffer, Client, Memory};
use options::Options;

vibe_rt::entry!(main);

/// Status (CPU, memory) sampling period while the panel is visible.
const STATUS_PERIOD_MS: u64 = 2000;
/// On a vertical-sync display, a frame whose damage is known to exceed this fraction of the
/// screen before it renders is heavy: started at once (see [`vibe_wm::pacing`]).
const HEAVY_FRACTION: u64 = 16;
/// Fixed wait items before the client channels: input, listener, timer, display.
const FIXED_ITEMS: usize = 4;
/// Clients the glue serves: one wait slot each, within the kernel's `wait_many` limit (less
/// the wallpaper loader's and the screencast's slots, after them).
const MAX_CLIENTS: usize = limits::WAIT_MANY_MAX - FIXED_ITEMS - 2;

fn ms(ns: u64) -> u64 {
    ns / 1_000_000
}

fn load_font(path: &str) -> Option<&'static Font<'static>> {
    let bytes = vibe_rt::fs::map_static(path).ok()?;
    vibe_ui::leak_font(bytes)
}

/// CPU load from the kernel's per-CPU idle counters.
#[derive(Default)]
struct Sampler {
    idle_ns: u64,
    at_ns: u64,
    /// `perfpanel`: this sample is offset.
    flip: bool,
    /// The supply state ([`Status::power`]), read every few samples (a handful of firmware
    /// mailbox calls), and the samples until the next read.
    power: u8,
    power_in: u8,
}

impl Sampler {
    fn sample(&mut self) -> Option<Status> {
        let s = sysinfo::system().ok()?;
        let n = (s.cpu_count as usize).clamp(1, s.idle_ns.len());
        let idle: u64 = s.idle_ns[..n].iter().sum();
        let (di, dt) = (
            idle.saturating_sub(self.idle_ns),
            s.uptime_ns.saturating_sub(self.at_ns),
        );
        self.idle_ns = idle;
        self.at_ns = s.uptime_ns;
        let total = dt.saturating_mul(n as u64).max(1);
        let cpu = 100u64.saturating_sub(di.min(total) * 100 / total) as u8;
        if self.power_in == 0 {
            self.power_in = 5;
            if let Ok(p) = sysinfo::power() {
                use vibe_rt::abi::power as pw;
                let now = pw::UNDER_VOLTAGE | pw::THROTTLED;
                self.power = if p.throttled & now != 0 {
                    2
                } else if p.throttled & (pw::UNDER_VOLTAGE << pw::SINCE_BOOT) != 0 {
                    1
                } else {
                    0
                };
            }
        }
        self.power_in -= 1;
        Some(Status {
            cpu,
            mem_used: s.total_ram.saturating_sub(s.free_ram) / 1024,
            mem_total: s.total_ram / 1024,
            power: self.power,
        })
    }
}

/// Frame-time and latency statistics (logged with the `perf` option).
#[derive(Default)]
struct Perf {
    frames: u32,
    render_ns: u64,
    render_max: u64,
    present_ns: u64,
    pixels: u64,
    window_start: u64,
    /// Kernel time of a key press whose effect has not been presented yet, and the engine's
    /// commit count then.
    key_pending: Option<(u64, u64)>,
    key_lat: Vec<u64>,
    /// Pointer latency, motion frame rate, missed vertical syncs.
    ptr: probe::PtrStats,
}

/// A present in flight.
#[derive(Clone, Copy)]
struct InFlight {
    /// Render start, render end and the present returning (ns).
    t0: u64,
    t1: u64,
    t2: u64,
    /// Includes a commit made after a key press.
    key: bool,
    /// Kernel time of the newest pointer motion this frame shows (when it shows new motion).
    motion: Option<u64>,
    /// Known to be heavy before it rendered (started at once).
    heavy: bool,
    /// The vertical sync it was started for and the budget then (`perfpointer`'s miss lines).
    aim: Option<u64>,
    budget: u64,
    /// Pixels it composited.
    pixels: u64,
    /// `perfpointer`: the Logo tap this frame is the first to show (its time).
    tap: Option<u64>,
}

/// `perf`: a theme switch requested by a client, timed until every window has been
/// repainted by its client and that frame is on screen.
struct ThemeProbe {
    t0: u64,
    windows: usize,
    /// Clients with a window that have not committed since the switch.
    waiting: Vec<vibe_wm::ClientId>,
    /// The frame showing the last repaint is being presented.
    presenting: bool,
}

/// A screen besides the primary one.
struct Screen {
    display: Display,
    fb: Framebuffer,
    /// Where it sits in the desktop.
    at: vibe_gfx::Rect,
    /// A present not yet known to be done (wait before drawing into `fb` again).
    pending: bool,
}

struct Compositor {
    opts: Options,
    /// The desktop fonts (the boot animation's wordmark).
    fonts: vibe_ui::Fonts,
    eng: Engine,
    store: prefs::Store,
    theme_probe: Option<ThemeProbe>,
    display: Display,
    input: InputQueue,
    fb: Framebuffer,
    listener: Listener,
    timer: Timer,
    root: Option<Handle>,
    /// init's service control, as a launcher holds it (handed on to `services` apps).
    services: Option<Handle>,
    /// Capabilities `apps.conf` grants to launched commands.
    grants: Vec<options::Grant>,
    /// Commands to start once the desktop is on screen (`/data/etc/autostart`).
    autostart: Vec<alloc::string::String>,
    /// `perfapp`: the command and argument to start once the first frame is on screen.
    perf_app: Option<(alloc::string::String, alloc::string::String)>,
    clients: Vec<Client>,
    decoder: input::Decoder,
    in_flight: Option<InFlight>,
    late_ema: u64,
    /// A display whose presents complete at a vertical sync (`FLAG_VSYNC`): frames start just
    /// before the sync they aim at (late latching, [`vibe_wm::pacing`]).
    pacer: Option<Pacer>,
    /// A due frame held back until this instant (ns, the advanced clock of [`Compositor::now`]).
    hold: Option<u64>,
    /// Pixels of the last present (vertical-sync displays: the next present copies them again).
    last_pixels: u64,
    /// The newest pointer motion a presented frame showed (kernel ns).
    shown_motion: u64,
    /// When the last frame that showed pointer motion completed (motion frame rate).
    motion_done: Option<u64>,
    /// `perfpointer`: the synthetic pointer, from the first frame on.
    probe: Option<probe::Probe>,
    probe_evs: Vec<InputEvent>,
    sampler: Sampler,
    next_status: u64,
    next_clock_sync: u64,
    perf: Perf,
    // Reused buffers (no per-frame allocation).
    rects: Vec<display::Rect>,
    items: Vec<WaitItem>,
    evs: Box<[InputEvent; 256]>,
    msg: Vec<u8>,
    hs: Vec<Handle>,
    raw: Vec<u32>,
    enc: Vec<u8>,
    enc_h: Vec<u32>,
    cursor: Box<[u32; 64 * 64]>,
    /// The cursor image's hotspot and whether it is shown (to put it on another screen).
    cursor_hot: Option<(u32, u32)>,
    /// Screens besides the primary one (`display`), placed to its right; empty: one screen.
    extra: Vec<Screen>,
    /// The screen showing the hardware cursor: 0 the primary, `k` `extra[k - 1]`.
    cursor_on: usize,
    first_frame: bool,
    /// The kernel moves the hardware cursor from pointer input (`DISPLAY_TRACK_CURSOR` on).
    kernel_cursor: bool,
    /// Large corrections of the pointer to the kernel's cursor logged so far.
    resyncs: u32,
    start_ns: u64,
    /// What the display's video planes show (as last set), and how many fit.
    video: Vec<vibe_wm::VideoOut>,
    video_shown: usize,
    /// Videos the display left without a plane, drawn here each frame (`videodraw`), and the
    /// row scratch for it.
    fallback: Vec<videodraw::Fallback>,
    fallback_rows: Vec<u8>,
    /// Pictures drawn that way and the time it took, since `fallback_since` (for the log).
    fallback_stats: (u32, u64),
    fallback_since: u64,
    /// The picture formats the display's video plane takes from clients
    /// (`vibe_proto::video_format_bit`).
    video_formats: u32,
    /// Windows animating on the display (`gpuanim`), and what the display was last given.
    anim: Option<animplanes::AnimPlanes>,
    anim_last: Vec<vibe_wm::AnimPlane>,
    /// Last logged window list and launcher / switcher state (`wmlog`).
    wm_seen: (Vec<vibe_wm::WindowInfo>, bool, bool),
    /// Debug builds with `--screencast`: the capture server ([`screencast`]).
    #[cfg(feature = "screencast")]
    cast: Option<screencast::Cast>,
    /// Where the screencast's channel is in `items` (after the clients and the loader).
    #[cfg(feature = "screencast")]
    cast_item: Option<usize>,
    /// The remote desktop server's view of the desktop, while it runs ([`mirror`]).
    mirror: Option<mirror::Mirror>,
    mirror_item: Option<usize>,
    /// Wallpaper pictures, decoded on a thread.
    wall: wallload::Loader,
    /// Where the loader's thread is in `items`, while it runs.
    wall_item: Option<usize>,
    /// The network, for the Bay top bar: signalled on link and configuration changes only
    /// (never for traffic), so a quiet network costs no wake-ups. `None` without a network.
    net: Option<vibe_rt::net::Watch>,
    net_item: Option<usize>,
    /// The board's identity: which fruit the boot animation shows.
    identity: Option<vibe_brand::Identity>,
}

fn main() -> i32 {
    let start_ns = Instant::now().as_nanos();
    let mut opts = Options::parse(process::args().skip(1));
    let (Some(display), Some(input)) = (Display::take_startup(), InputQueue::take_startup()) else {
        println!("compositor: needs the display and input handles");
        return 1;
    };
    let root = process::take_startup_handle_of_type(obj::RESOURCE);
    // init's service control (`vibe_rt::initctl`), handed on to `services` apps only.
    let services = vibe_rt::initctl::take_startup_for_launcher();
    let info = match display.info() {
        Ok(i) => i,
        Err(e) => {
            println!("compositor: display info: {:?}", e);
            return 1;
        }
    };
    // A plain framebuffer has no hardware cursor (draw it) and may have a fixed mode.
    opts.sw_cursor |= info.flags & vibe_rt::abi::display::FLAG_NO_HW_CURSOR != 0;
    let fixed = info.flags & vibe_rt::abi::display::FLAG_FIXED_MODE != 0;
    // The display's own list, when it has one (the Raspberry Pi: what the monitor and the HDMI
    // link support); none: any of the standard modes.
    let modes: Vec<vibe_proto::Resolution> = display
        .modes()
        .unwrap_or_default()
        .iter()
        .filter(|m| m.width <= u16::MAX as u32 && m.height <= u16::MAX as u32)
        .map(|m| vibe_proto::Resolution::new(m.width as u16, m.height as u16))
        .collect();
    let fonts = match (
        load_font("/fonts/Lato-Regular.ttf"),
        load_font("/fonts/Lato-Light.ttf"),
        load_font("/fonts/SourceCodePro-Regular.ttf"),
    ) {
        (Some(ui), Some(light), Some(mono)) => vibe_ui::Fonts { ui, light, mono },
        _ => {
            println!("compositor: cannot load the fonts in /fonts");
            return 1;
        }
    };
    let t_setup = Instant::now().as_nanos();
    let (apps, grants) = options::load_apps();
    let autostart = options::autostart(&apps);
    let perf_app = opts.perf_app.and_then(|v| options::perf_app(v, &apps));
    // The board's identity (raspberry, banana or none) and with it the default wallpaper.
    let identity = options::identity(process::args().skip(1));
    if let Some(i) = identity {
        println!("compositor: {} identity (wallpaper {})", i.board(), i.wallpaper());
    }
    let (settings, store) = prefs::load(process::args().skip(1), identity.map(|i| i.wallpaper()));
    // A persisted (or `res=`) mode other than the boot mode: switch before the first frame.
    let boot = vibe_proto::Resolution::new(info.width as u16, info.height as u16);
    let mut screen = Size::new(info.width as i32, info.height as i32);
    let want = settings.resolution;
    if want.width > 0 && want != boot {
        if fixed {
            println!(
                "compositor: resolution {} not offered (fixed mode), keeping {}",
                want, boot
            );
        } else if vibe_proto::display_resolution_allowed(want, boot, boot, &modes) {
            match display.set_mode(want.width as u32, want.height as u32) {
                Ok(()) => screen = Size::new(want.width as i32, want.height as i32),
                Err(e) => println!(
                    "compositor: cannot switch to {}: {:?}, keeping {}",
                    want, e, boot
                ),
            }
        } else {
            println!(
                "compositor: resolution {} not offered, keeping {}",
                want, boot
            );
        }
    }
    let fb = match display.map_framebuffer() {
        Ok(f) => f,
        Err(e) => {
            println!("compositor: cannot map the framebuffer: {:?}", e);
            return 1;
        }
    };
    // More screens (a second HDMI port, more virtio-gpu heads): to the primary's right, in
    // order, top-aligned. Each keeps the mode it booted in.
    let mut extra = Vec::new();
    let mut x = screen.w;
    for i in 1..4 {
        let Ok(Some(d)) = display.output(i) else { break };
        match (d.info(), d.map_framebuffer()) {
            (Ok(inf), Ok(f)) => {
                let at = vibe_gfx::Rect::new(x, 0, inf.width as i32, inf.height as i32);
                x += at.w;
                extra.push(Screen { display: d, fb: f, at, pending: false });
            }
            (Err(e), _) | (_, Err(e)) => println!("compositor: screen {}: {:?}, not used", i, e),
        }
    }
    let listener = match service::register("compositor") {
        Ok(l) => l,
        Err(e) => {
            println!("compositor: cannot register the service: {:?}", e);
            return 1;
        }
    };
    let Ok(timer) = Timer::create() else {
        println!("compositor: no timer");
        return 1;
    };
    let cfg = Config {
        screen,
        scale: settings.scale,
        boot_screen: Some(Size::new(info.width as i32, info.height as i32)),
        fixed_resolution: fixed,
        modes: modes.clone(),
        dark: settings.dark,
        layout: vibe_wm::Layout::from_code(&settings.layout).unwrap_or_default(),
        reduce_motion: settings.reduce_motion,
        software_cursor: opts.sw_cursor,
        tz_minutes: settings.tz_minutes,
        clock_24h: settings.clock_24h,
        sound_output: settings.sound_output,
        volume: settings.volume,
        wallpaper: settings.wallpaper.clone(),
        wallpaper_minutes: settings.wallpaper_minutes,
        window_style: settings.window_style,
        accent: settings.accent,
        gpu_anim: settings.gpu_anim,
        mirror: settings.mirror,
        screen_side: settings.screen_side,
        dock_pins: settings.dock_pins.clone(),
        apps: if identity.is_some() {
            // The About entry opens "About RustPi" there.
            apps.into_iter()
                .map(|mut a| {
                    if a.command == "/bin/about" {
                        a.name = alloc::string::String::from("About RustPi");
                    }
                    a
                })
                .collect()
        } else {
            apps
        },
        identity,
        // Presents completing at vertical syncs pace the frames there (one in flight at a time),
        // and a frame held for a growing budget starts less than a period after the last: the
        // engine's grid must not hold it back past its start.
        frame_interval_ms: if info.flags & vibe_rt::abi::display::FLAG_VSYNC != 0 {
            8
        } else {
            Config::default().frame_interval_ms
        },
        ..Config::default()
    };
    let napps = cfg.apps.len();
    let mut eng = Engine::new(cfg, fonts);
    let t_engine = Instant::now().as_nanos();
    println!(
        "compositor: {}x{}, {} apps, layout {}, {} theme, tz {:+} min, scale {} %{}{}{} (setup {} us, engine {} us)",
        screen.w,
        screen.h,
        napps,
        eng.layout().short_name(),
        if settings.dark { "dark" } else { "light" },
        settings.tz_minutes,
        eng.scale().percent(),
        if opts.sw_cursor {
            ", software cursor"
        } else {
            ""
        },
        if fixed {
            alloc::string::String::from(", fixed mode")
        } else if !modes.is_empty() {
            let list: Vec<alloc::string::String> =
                modes.iter().map(|m| alloc::format!("{m}")).collect();
            alloc::format!(", modes {}", list.join(" "))
        } else {
            alloc::string::String::new()
        },
        if root.is_some() {
            ""
        } else {
            ", no power control"
        },
        (t_setup - start_ns) / 1000,
        (t_engine - t_setup) / 1000,
    );
    eng.set_video_formats(video_formats(&info));
    eng.set_screens_connected(1 + extra.len() as u8);
    let pacer = (info.flags & vibe_rt::abi::display::FLAG_VSYNC != 0).then(|| {
        println!(
            "compositor: presents complete at vertical sync, {}.{:03} Hz: frames start {}",
            info.refresh_mhz / 1000,
            info.refresh_mhz % 1000,
            if opts.no_latch {
                "at once (nolatch)"
            } else {
                "just before the sync"
            }
        );
        Pacer::new(info.refresh_mhz)
    });
    let mut c = Compositor {
        opts,
        fonts,
        eng,
        store,
        theme_probe: None,
        display,
        input,
        fb,
        listener,
        timer,
        root,
        services,
        grants,
        autostart,
        perf_app,
        clients: Vec::new(),
        decoder: input::Decoder::default(),
        in_flight: None,
        late_ema: 0,
        pacer,
        hold: None,
        last_pixels: 0,
        shown_motion: 0,
        motion_done: None,
        probe: None,
        probe_evs: Vec::new(),
        sampler: Sampler::default(),
        next_status: 0,
        next_clock_sync: 0,
        perf: Perf::default(),
        rects: Vec::with_capacity(32),
        items: Vec::with_capacity(limits::WAIT_MANY_MAX),
        evs: Box::new([InputEvent::default(); 256]),
        msg: Vec::with_capacity(512),
        hs: Vec::with_capacity(4),
        raw: Vec::with_capacity(4),
        enc: Vec::with_capacity(256),
        enc_h: Vec::new(),
        cursor: Box::new([0; 64 * 64]),
        cursor_hot: None,
        extra,
        cursor_on: 0,
        first_frame: true,
        kernel_cursor: false,
        resyncs: 0,
        video: Vec::new(),
        video_shown: 0,
        fallback: Vec::new(),
        fallback_rows: Vec::new(),
        fallback_stats: (0, 0),
        fallback_since: 0,
        video_formats: video_formats(&info),
        anim: None,
        anim_last: Vec::new(),
        start_ns,
        wm_seen: (Vec::new(), false, false),
        #[cfg(feature = "screencast")]
        cast: screencast::Cast::start(),
        #[cfg(feature = "screencast")]
        cast_item: None,
        mirror: None,
        mirror_item: None,
        wall: wallload::Loader::default(),
        wall_item: None,
        net: vibe_rt::net::Watch::new().ok(),
        net_item: None,
        identity,
    };
    // JPEG wallpapers: the VideoCore's decoder, through a resource reduced to `MEDIA`.
    c.wall.media = c.root.as_ref().and_then(|r| {
        r.duplicate(vibe_rt::abi::rights::BASIC | vibe_rt::abi::rights::MEDIA).ok()
    });
    // Window animations on the display's planes (one that takes ARGB pictures over the
    // framebuffer: the Pi's, not the Amlogic boards'): its memory comes through `MEDIA` too.
    if anim_planes(&info)
        && !c.opts.no_gpu_anim
        && let Some(m) = c.root.as_ref().and_then(|r| {
            r.duplicate(vibe_rt::abi::rights::BASIC | vibe_rt::abi::rights::MEDIA).ok()
        })
    {
        c.anim = Some(animplanes::AnimPlanes::new(m));
        c.eng.set_anim_planes(true);
        println!("compositor: window animations can run on the display's planes (Settings -> Appearance; gpuanim=off: never)");
    }
    c.net_changed();
    if !c.extra.is_empty() {
        c.arrange_screens();
    }
    // The remote desktop server, when its settings turn it on.
    c.reload_remote_desktop();
    c.setup_cursor();
    c.run()
}

impl Compositor {
    fn setup_cursor(&mut self) {
        // Start where the pointer really is (after a restart it is not the screen centre).
        if let Ok(i) = self.display.info()
            && (0..i.width as i32).contains(&i.cursor_x)
            && (0..i.height as i32).contains(&i.cursor_y)
            && (i.cursor_x, i.cursor_y) != (0, 0)
        {
            self.eng.pointer_motion(0, i.cursor_x, i.cursor_y);
        }
        let p = self.eng.pointer();
        let _ = self.display.move_cursor(p.x, p.y);
        if self.opts.sw_cursor {
            let _ = self.display.hide_cursor();
            let _ = self.display.track_cursor(false);
            let _ = self.eng.take_cursor();
        } else if !self.extra.is_empty() {
            // The kernel tracks a cursor on one screen only: with several the compositor puts
            // it on the screen under the pointer itself.
            let _ = self.display.track_cursor(false);
            for s in &self.extra {
                let _ = s.display.hide_cursor();
            }
            self.kernel_cursor = false;
        } else {
            self.kernel_cursor = self.display.track_cursor(true).is_ok();
        }
    }

    /// Puts the pointer where the kernel shows the hardware cursor, after relative motion.
    ///
    /// Both follow a mouse's moves, each on its own: the kernel at once (it moves the cursor
    /// on screen), the engine as it reads them. With absolute input every event says where
    /// the pointer is, but relative moves never bring two positions that came apart back
    /// together, and clicks would land off the cursor for good. They come apart when the
    /// compositor places the cursor while moves are queued: at a mode switch (~0.4 s on the
    /// Pi), moves made meanwhile are applied by the kernel before the switch resets its
    /// position and by the engine after it. The cursor on screen is what the user aims with,
    /// so the kernel's position wins. It may be a few events ahead of what was read (those
    /// are then applied twice until the next batch); clicks are at most that far off.
    fn follow_kernel_cursor(&mut self, now: u64) {
        if !core::mem::take(&mut self.decoder.relative) || !self.kernel_cursor {
            return;
        }
        if let Ok(i) = self.display.info() {
            let p = self.eng.pointer();
            let (dx, dy) = (i.cursor_x - p.x, i.cursor_y - p.y);
            // More than a batch's lag: the two had come apart (logged a few times only).
            if (dx.abs() > 8 || dy.abs() > 8) && self.resyncs < 5 {
                self.resyncs += 1;
                println!("compositor: pointer moved to the cursor ({dx:+}, {dy:+} px)");
            }
            self.eng.pointer_motion(now, i.cursor_x, i.cursor_y);
        }
    }

    fn run(&mut self) -> i32 {
        if self.opts.boot_anim {
            // A wallpaper picture starts loading now: the animation hides the wait.
            let (_, now) = self.now();
            self.flush_outputs(now);
            self.boot_animation();
        }
        loop {
            let (now_ns, now) = self.now();
            self.periodic(now);
            self.probe_step(now_ns, now);
            self.eng.tick(now);
            // The video planes move with the frame that shows their windows' new places: while
            // a frame waits (the last one not on screen yet, the frame interval, or the pacer
            // holding it for the vertical sync), a moved window's picture would run ahead of it
            // (a drag). New pictures go up at once, in
            // the places on screen (before a frame that may take a while to draw): a client
            // gives a picture's buffer back to its decoder once a newer one has been shown for
            // a while, and the display must not be showing it then (a resize drag kept the
            // planes a picture or two behind, showing buffers being decoded into).
            self.sync_video(false);
            if self.frame(now_ns, now) {
                self.sync_video(true);
            }
            self.flush_outputs(now);
            let requested = self.arm_timer(now_ns);
            if let Err(e) = self.wait() {
                println!("compositor: wait failed: {:?}", e);
                return 1;
            }
            if self.items[2].observed & signals::SIGNALED != 0
                && let Some(req) = requested
            {
                let late = Instant::now().as_nanos().saturating_sub(req);
                self.late_ema = ((self.late_ema * 7 + late.min(8_000_000)) / 8).min(8_000_000);
            }
            self.dispatch();
        }
    }

    /// The RustPi boot animation (`bootanim`; the Raspberry Pi's and the Banana Pi's command
    /// lines), played once before the first desktop frame: the logo (the board's fruit in the
    /// cog) assembles, the wordmark rises, the bar fills.
    /// It runs in real time only until the desktop is ready (at once, or when a wallpaper
    /// picture has loaded), then finishes in half a second; at most
    /// 5.4 s, and a key or click skips it. Drawn straight into the framebuffer: the whole
    /// screen once, then only the animated area, at ~30 frames per second.
    fn boot_animation(&mut self) {
        const END_S: f32 = vibe_brand::BOOT_LOOP * 0.9;
        const FRAME: core::time::Duration = core::time::Duration::from_millis(33);
        // Once the desktop is ready the rest of the animation plays this fast (seconds): the
        // logo completes and the bar fills instead of being cut off.
        const FINISH_S: f32 = 0.5;
        let mut rast = vibe_gfx::Rasterizer::new();
        let mut cache = vibe_gfx::GlyphCache::new(1 << 20);
        let start = Instant::now();
        let mut full = true;
        let mut frames = 0u32;
        let mut evs = [InputEvent::default(); 32];
        // The animation's own clock: real time until the desktop is ready, then faster.
        let (mut t, mut speed, mut last) = (0.0f32, 1.0f32, start);
        let mut ready_ms = None;
        loop {
            let now = Instant::now();
            t += (now - last).as_secs_f32() * speed;
            last = now;
            if ready_ms.is_none() && self.desktop_ready() {
                ready_ms = Some((now - start).as_millis());
                speed = ((END_S - t) / FINISH_S).max(1.0);
            }
            if t > END_S {
                break;
            }
            let (w, h, stride) = (
                self.fb.width() as i32,
                self.fb.height() as i32,
                self.fb.stride(),
            );
            let Some(mut canvas) = Canvas::new(self.fb.pixels(), w, h, stride) else {
                return;
            };
            let mut f = vibe_brand::Fonts {
                sans: self.fonts.ui,
                mono: self.fonts.mono,
                cache: &mut cache,
            };
            // The board's fruit; the raspberry where there is no board identity (QEMU).
            let id = self.identity.unwrap_or(vibe_brand::Identity::RaspberryPi);
            vibe_brand::draw_boot_frame_of(id, &mut canvas, &mut rast, &mut f, t, full);
            let r = if full {
                vibe_gfx::Rect::new(0, 0, w, h)
            } else {
                vibe_brand::boot_area(w, h).intersect(&vibe_gfx::Rect::new(0, 0, w, h))
            };
            full = false;
            frames += 1;
            if self
                .display
                .present(&[display::Rect::new(
                    r.x as u32, r.y as u32, r.w as u32, r.h as u32,
                )])
                .is_ok()
            {
                let mut done = [wait_item(&self.display, signals::PRESENT_DONE)];
                let _ = wait_many(&mut done, Some(Instant::now() + FRAME * 4));
            }
            // A key press or a click skips the rest.
            let mut skip = false;
            while let Ok(n) = self.input.read(&mut evs) {
                if n == 0 {
                    break;
                }
                skip |= evs[..n]
                    .iter()
                    .any(|e| e.ev_type == vibe_rt::abi::input::EV_KEY && e.value == 1);
            }
            if skip {
                break;
            }
            vibe_rt::time::sleep_until(start + FRAME * frames);
        }
        println!(
            "compositor: boot animation, {} frames in {} ms (desktop ready at {} ms)",
            frames,
            (Instant::now() - start).as_millis(),
            ready_ms.map_or(alloc::string::String::from("-"), |m| alloc::format!("{m}"))
        );
        // A wallpaper picture that arrived meanwhile is on the first frame.
        if self.desktop_ready() {
            let (done, next) = self.wall.take_done();
            let (_, now) = self.now();
            for d in done.into_iter().chain(next) {
                self.wallpaper_done(d, now);
            }
        }
    }

    /// The desktop can be shown: everything is set up before the boot animation starts but a
    /// wallpaper picture, which may still be loading.
    fn desktop_ready(&self) -> bool {
        let Some(h) = self.wall.handle() else { return true };
        let mut item = [wait_item(h, signals::TERMINATED)];
        let _ = wait_many(&mut item, Some(Instant::now()));
        item[0].observed & signals::TERMINATED != 0
    }

    /// The time in ns, and the engine's time in ms. The latter runs ahead by the measured
    /// host timer lateness: the timer is armed that much early, and a wake-up that early must
    /// count as on time (or the loop would spin until the deadline really passes).
    fn now(&self) -> (u64, u64) {
        let ns = Instant::now().as_nanos();
        (ns, ms(ns + self.late_ema) + 1)
    }

    /// Wall clock re-sync (minute granularity) and status samples.
    fn periodic(&mut self, now: u64) {
        if now >= self.next_clock_sync {
            let local = vibe_rt::time::wall_clock_ns()
                .ok()
                .map(|ns| (ns / 1_000_000) as i64 + self.eng.timezone() as i64 * 60_000);
            // No wall clock yet (NTP still on its way, e.g. while WiFi joins): look again soon.
            let again = if local.is_some() { 60_000 } else { 2_000 };
            self.eng.set_wall_clock(now, local);
            self.next_clock_sync = now + again;
        }
        if now >= self.next_status && self.eng.panel_visible() {
            if let Some(mut s) = self.sampler.sample() {
                if self.opts.perf_panel {
                    self.sampler.flip = !self.sampler.flip;
                    if self.sampler.flip {
                        s.cpu = (s.cpu + 37) % 100;
                    }
                }
                self.eng.set_status(s);
            }
            self.next_status = now + STATUS_PERIOD_MS;
        }
        self.store.tick(now);
    }

    /// Renders and presents a frame if one is due and the previous one has completed, unless
    /// the pacer holds it back for the vertical sync (then [`Compositor::hold`] is when).
    /// Returns false while a frame waits to be drawn (the last one is not on screen yet, the
    /// frame interval has not passed, or the pacer holds it), true once one was presented or
    /// nothing needed drawing.
    fn frame(&mut self, now_ns: u64, now: u64) -> bool {
        self.hold = None;
        if self.in_flight.is_some() {
            return false;
        }
        if !self.eng.frame_due(now) {
            return !self.eng.wants_frame();
        }
        // Pixels known before rendering: the damage so far and, on a flipping display, the last
        // present's (copied again into the other buffer by this present).
        let pending = self.eng.pending_damage_area() + self.last_pixels;
        // Known to be heavy (an animation, a large damage): started at once, as without pacing,
        // and left out of the budget.
        let area = self.fb.width() as u64 * self.fb.height() as u64;
        let heavy =
            self.pacer.is_some() && (self.eng.animating() || pending > area / HEAVY_FRACTION);
        // Compared on the advanced clock, like every deadline the timer is armed early for.
        if !self.opts.no_latch
            && !heavy
            && let Some(p) = &self.pacer
            && let Start::At(t) = p.start(now_ns + self.late_ema, pending)
        {
            self.hold = Some(t);
            return false;
        }
        let motion = (self.decoder.last_motion_ns > self.shown_motion)
            .then_some(self.decoder.last_motion_ns);
        // Does this frame show a client's answer to the pending key press?
        let key = self
            .perf
            .key_pending
            .is_some_and(|(_, c)| self.eng.stats().commits > c);
        let t0 = Instant::now().as_nanos();
        let (w, h, stride) = (
            self.fb.width() as i32,
            self.fb.height() as i32,
            self.fb.stride(),
        );
        // The other screens: their previous present must be done before drawing again.
        for s in &mut self.extra {
            if core::mem::take(&mut s.pending) {
                let _ = s.display.wait_present_done(Some(Instant::after(
                    vibe_rt::time::Duration::from_millis(100),
                )));
            }
        }
        let mirror = self.eng.screen_arrangement().0;
        let damage = {
            let Some(canvas) = Canvas::new(self.fb.pixels(), w, h, stride) else {
                return true;
            };
            let mut targets = alloc::vec![canvas];
            for s in self.extra.iter_mut().filter(|_| !mirror) {
                let (sw, sh, ss) = (s.fb.width() as i32, s.fb.height() as i32, s.fb.stride());
                if let Some(c) = Canvas::new_at(s.fb.pixels(), sw, sh, ss, s.at.x, s.at.y) {
                    targets.push(c);
                }
            }
            self.eng.render_outputs(now, &mut targets)
        };
        if mirror {
            self.mirror_screens(&damage);
        }
        for s in self.extra.iter_mut().filter(|_| !mirror) {
            let rects: Vec<display::Rect> = damage
                .iter()
                .map(|r| r.intersect(&s.at))
                .filter(|r| !r.is_empty())
                .map(|r| {
                    display::Rect::new(
                        (r.x - s.at.x) as u32,
                        (r.y - s.at.y) as u32,
                        r.w as u32,
                        r.h as u32,
                    )
                })
                .collect();
            if !rects.is_empty() {
                match s.display.present(&rects) {
                    Ok(_) => s.pending = true,
                    Err(e) => println!("compositor: present on another screen failed: {:?}", e),
                }
            }
        }
        self.draw_fallback(w, h, stride);
        let t1 = Instant::now().as_nanos();
        for c in &mut self.clients {
            c.commits = 0;
        }
        self.rects.clear();
        for r in damage.iter() {
            let r = r.intersect(&vibe_gfx::Rect::new(0, 0, w, h));
            if !r.is_empty() {
                self.rects.push(display::Rect::new(
                    r.x as u32, r.y as u32, r.w as u32, r.h as u32,
                ));
            }
        }
        if self.rects.is_empty() {
            // An update the remote desktop server let through while this frame was due
            // waits for nothing more.
            let stride = self.fb.stride();
            if let Some(m) = self.mirror.as_mut() {
                m.update(self.fb.pixels(), stride, &mut self.eng);
            }
            return true;
        }
        if let Some(p) = &mut self.theme_probe
            && p.waiting.is_empty()
        {
            p.presenting = true;
        }
        match self.display.present(&self.rects) {
            Ok(_) => {
                let t2 = Instant::now().as_nanos();
                self.in_flight = Some(InFlight {
                    t0,
                    t1,
                    t2,
                    key,
                    motion,
                    heavy,
                    aim: self.pacer.as_ref().and_then(|p| p.next_vsync(t0)),
                    budget: self.pacer.as_ref().map_or(0, |p| p.budget_for(pending)),
                    pixels: damage.area() + self.last_pixels,
                    tap: self.probe.as_mut().and_then(|p| p.tap.take()),
                });
                if let Some(m) = motion {
                    self.shown_motion = m;
                }
                if let Some(p) = &mut self.pacer {
                    p.presented(t0, t2, damage.area() + self.last_pixels, !heavy);
                    self.last_pixels = damage.area();
                }
            }
            Err(e) => println!("compositor: present failed: {:?}", e),
        }
        if let Some(m) = self.mirror.as_mut()
            && m.watching
        {
            let rs: Vec<(u32, u32, u32, u32)> =
                self.rects.iter().map(|r| (r.x, r.y, r.w, r.h)).collect();
            let stride = self.fb.stride();
            m.presented(self.fb.pixels(), stride, &rs, &mut self.eng);
            let (text, seq) = self.eng.clipboard();
            m.clipboard(text, seq);
        }
        #[cfg(feature = "screencast")]
        if let Some(c) = &mut self.cast {
            let rs: Vec<(u32, u32, u32, u32)> =
                self.rects.iter().map(|r| (r.x, r.y, r.w, r.h)).collect();
            let (fw, fh, fs) = (self.fb.width(), self.fb.height(), self.fb.stride());
            c.presented(self.fb.pixels(), fw, fh, fs, &rs);
        }
        // Only settled states (no animation in progress).
        if self.opts.wmlog && !self.eng.wants_frame() {
            self.log_windows();
        }
        if self.opts.perf {
            let p = &mut self.perf;
            p.frames += 1;
            p.render_ns += t1 - t0;
            p.render_max = p.render_max.max(t1 - t0);
            p.pixels += damage.area();
        }
        true
    }

    /// Draws the videos the display left without a plane into their windows' areas (only
    /// where the framebuffer is not opaque: the area the engine has just repainted).
    fn draw_fallback(&mut self, w: i32, h: i32, stride: usize) {
        if self.fallback.is_empty() {
            return;
        }
        let t0 = Instant::now().as_nanos();
        for f in &self.fallback {
            let Some(c) = self.clients.iter_mut().find(|c| c.id == f.client) else {
                continue;
            };
            let Some(b) = c
                .videos
                .iter_mut()
                .find(|b| b.window == f.window && b.index == f.index)
            else {
                continue;
            };
            if b.map.is_none() {
                b.map = videodraw::map(b);
            }
            let b: &clients::VideoBuffer = b;
            let Some(m) = &b.map else { continue };
            videodraw::draw(self.fb.pixels(), stride, (w, h), f, b, m, &mut self.fallback_rows);
        }
        let t1 = Instant::now().as_nanos();
        let (n, ns) = &mut self.fallback_stats;
        *n += 1;
        *ns += t1 - t0;
        if t1 - self.fallback_since >= 10_000_000_000 {
            if *n > 0 {
                println!(
                    "compositor: drawing {} video(s) without a plane: {} frames, {} us each",
                    self.fallback.len(),
                    n,
                    *ns / 1000 / *n as u64
                );
            }
            self.fallback_stats = (0, 0);
            self.fallback_since = t1;
        }
    }

    /// Puts what the engine wants on the display's video planes, when that changed. The
    /// kernel shows the topmost it has room for (one on the Amlogic boards).
    /// `places`: the windows' places on screen too (with a presented frame), else only their
    /// pictures (the places already on the display kept; new videos and animations wait).
    fn sync_video(&mut self, places: bool) {
        let mut want = self.eng.video_out(vibe_rt::abi::display::VIDEO_PLANES_MAX);
        let anim = if self.anim.is_some() && places { self.eng.anim_planes() } else { self.anim_last.clone() };
        if !places {
            let mut shown = self.video.clone();
            for v in &mut shown {
                if let Some(w) = want.iter().find(|w| w.client == v.client && w.window == v.window && w.slot == v.slot) {
                    v.index = w.index;
                }
            }
            want = shown;
        }
        if want == self.video && anim == self.anim_last {
            return;
        }
        let r =
            |x: vibe_gfx::Rect| display::Rect::new(x.x as u32, x.y as u32, x.w as u32, x.h as u32);
        // Each video plane with the index of its wish in `want` (for the ones left out).
        let mut from: Vec<usize> = Vec::new();
        let planes: Vec<vibe_rt::abi::VideoPlane> = want
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let c = self.clients.iter().find(|c| c.id == v.client)?;
                let b = c
                    .videos
                    .iter()
                    .find(|b| b.window == v.window && b.index == v.index)?;
                let crop =
                    v.crop
                        .intersect(&vibe_gfx::Rect::new(0, 0, b.width as i32, b.height as i32));
                from.push(i);
                Some(vibe_rt::abi::VideoPlane {
                    vmo: vibe_rt::handle::AsHandle::as_handle(&b.vmo).raw(),
                    format: match b.format {
                        vibe_proto::VIDEO_SAND8 => vibe_rt::abi::display::VIDEO_SAND8,
                        vibe_proto::VIDEO_SAND10 => vibe_rt::abi::display::VIDEO_SAND10,
                        vibe_proto::VIDEO_NV12 => vibe_rt::abi::display::VIDEO_NV12,
                        _ => vibe_rt::abi::display::VIDEO_I420,
                    },
                    flags: if b.bt709 {
                        vibe_rt::abi::display::VIDEO_BT709
                    } else {
                        0
                    },
                    width: b.width,
                    height: b.height,
                    offsets: b.offsets,
                    pitches: b.pitches,
                    src: r(crop),
                    dst: r(v.dst),
                })
            })
            .collect();
        let mut planes = planes;
        if let Some(a) = &mut self.anim {
            let room = vibe_rt::abi::display::VIDEO_PLANES_MAX - planes.len().min(vibe_rt::abi::display::VIDEO_PLANES_MAX);
            a.planes(&self.eng, &anim[..anim.len().min(room)], &mut planes);
        }
        self.anim_last = anim;
        let videos = from.len();
        let left_out = match self.display.set_video(&planes) {
            Ok(n) => {
                if n < planes.len() && n != self.video_shown {
                    println!(
                        "compositor: {} videos, the display has room for {}: the lowest are drawn by the compositor",
                        planes.len(),
                        n
                    );
                }
                self.video_shown = n;
                // The kernel keeps the topmost `n` after a stable sort that puts the planes
                // over the framebuffer (the animations', after the videos) last: the videos
                // left out are the first ones.
                videos.min(planes.len() - n.min(planes.len()))
            }
            Err(e) => {
                println!("compositor: video planes: {:?}", e);
                let _ = self.display.set_video(&[]);
                videos
            }
        };
        let fallback: Vec<videodraw::Fallback> = from[..left_out]
            .iter()
            .map(|&i| {
                let v = &want[i];
                videodraw::Fallback {
                    client: v.client,
                    window: v.window,
                    index: v.index,
                    dst: v.dst,
                    crop: v.crop,
                    above: want[i + 1..]
                        .iter()
                        .map(|o| o.dst)
                        .filter(|r| r.intersects(&v.dst))
                        .collect(),
                }
            })
            .collect();
        if fallback != self.fallback {
            // Repainted: the window's transparent area again, then the picture drawn over it
            // (or, for one that got a plane back, left transparent for it).
            for f in self.fallback.iter().chain(fallback.iter()) {
                self.eng.damage_rect(f.dst);
            }
            self.fallback = fallback;
        }
        // Not retried until the engine wants something else.
        self.video = want;
    }

    /// Arms the timer for the earliest deadline; returns it (ns) if any.
    fn arm_timer(&mut self, now_ns: u64) -> Option<u64> {
        let mut deadline = if self.pacer.is_some() {
            // A held frame waits for its instant, one in flight for PRESENT_DONE: the engine's
            // frame deadline ("now" while a frame is due) would only spin the loop.
            let frame = if self.in_flight.is_some() {
                None
            } else if let Some(h) = self.hold {
                Some(h)
            } else {
                self.eng
                    .frame_deadline()
                    .map(|t| t.saturating_mul(1_000_000))
            };
            let tick = self
                .eng
                .tick_deadline()
                .map(|t| t.saturating_mul(1_000_000));
            match (frame, tick) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        } else {
            self.eng
                .next_deadline()
                .map(|t| t.saturating_mul(1_000_000))
        };
        if let Some(s) = self.probe.as_ref().and_then(|p| p.deadline()) {
            deadline = Some(deadline.map_or(s, |d| d.min(s)));
        }
        if self.eng.panel_visible() {
            let s = self.next_status * 1_000_000;
            deadline = Some(deadline.map_or(s, |d| d.min(s)));
        }
        if let Some(t) = self.store.deadline() {
            let s = t.saturating_mul(1_000_000);
            deadline = Some(deadline.map_or(s, |d| d.min(s)));
        }
        if self.opts.perf && self.perf.frames > 0 {
            let s = self.perf.window_start + 2_000_000_000;
            deadline = Some(deadline.map_or(s, |d| d.min(s)));
        }
        let d = deadline.map(|d| d.saturating_sub(self.late_ema).max(now_ns));
        let _ = self.timer.set(d.map(Instant::from_nanos));
        d
    }

    fn wait(&mut self) -> Result<usize, Error> {
        self.items.clear();
        self.items.push(wait_item(&self.input, signals::READABLE));
        self.items
            .push(wait_item(&self.listener, signals::READABLE));
        self.items.push(wait_item(&self.timer, signals::SIGNALED));
        // PRESENT_DONE is level-triggered (asserted while idle): wait for it only in flight.
        let ds = if self.in_flight.is_some() {
            signals::PRESENT_DONE
        } else {
            0
        };
        self.items.push(wait_item(&self.display, ds));
        for c in &self.clients {
            let mut s = signals::PEER_CLOSED;
            if c.readable() {
                s |= signals::READABLE;
            }
            if !c.outbox.is_empty() {
                s |= signals::WRITABLE;
            }
            self.items.push(wait_item(&c.ch, s));
        }
        // After the clients, so their indices stay 4.. .
        self.wall_item = self.wall.handle().map(|h| {
            self.items.push(wait_item(h, signals::TERMINATED));
            self.items.len() - 1
        });
        self.net_item = self.net.as_ref().map(|w| {
            self.items.push(wait_item(w, vibe_rt::net::Watch::SIGNAL));
            self.items.len() - 1
        });
        self.mirror_item = self.mirror.as_ref().map(|m| {
            self.items.push(wait_item(
                m.channel(),
                signals::READABLE | signals::PEER_CLOSED,
            ));
            self.items.len() - 1
        });
        #[cfg(feature = "screencast")]
        {
            self.cast_item = self.cast.as_ref().map(|c| {
                self.items.push(wait_item(c.channel(), screencast::SIGNALS));
                self.items.len() - 1
            });
        }
        wait_many(&mut self.items, None)
    }

    /// Handles everything the wait reported.
    fn dispatch(&mut self) {
        #[cfg(feature = "screencast")]
        if let Some(c) = &mut self.cast
            && self
                .cast_item
                .and_then(|k| self.items.get(k))
                .is_some_and(|i| i.observed & screencast::SIGNALS != 0)
        {
            let (w, h, stride) = (self.fb.width(), self.fb.height(), self.fb.stride());
            let _evs = c.poked(self.fb.pixels(), w, h, stride);
            #[cfg(feature = "remote-input")]
            if !_evs.is_empty() {
                let (_, now) = self.now();
                self.decoder.feed(&mut self.eng, now, &_evs);
                // The kernel moves the hardware cursor from real devices only.
                if !self.opts.sw_cursor {
                    let p = self.eng.pointer();
                    let _ = self.display.move_cursor(p.x, p.y);
                }
            }
        }
        if self
            .mirror_item
            .and_then(|k| self.items.get(k))
            .is_some_and(|i| i.observed != 0)
        {
            self.mirror_asked();
        }
        let (_, now) = self.now();
        if self.items[3].observed & signals::PRESENT_DONE != 0
            && let Some(f) = self.in_flight.take()
        {
            let done = Instant::now().as_nanos();
            self.perf.present_ns += done - f.t1;
            if f.key
                && let Some((k, _)) = self.perf.key_pending.take()
            {
                self.perf.key_lat.push(done.saturating_sub(k));
            }
            self.completed(&f, done);
            if let Some(p) = self.theme_probe.take_if(|p| p.presenting) {
                println!(
                    "compositor: perf theme switch: {} clients repainted, on screen in {} us",
                    p.windows,
                    (done - p.t0) / 1000
                );
            }
            if self.first_frame {
                self.first_frame = false;
                if self.opts.perf_pointer {
                    let (w, h) = (self.fb.width() as i32, self.fb.height() as i32);
                    self.probe = Some(probe::Probe::new(done, w, h));
                }
                if let Some((command, arg)) = self.perf_app.take() {
                    let hs = self.grant(&command);
                    let line = if arg.is_empty() {
                        command.clone()
                    } else {
                        alloc::format!("{command} {arg}")
                    };
                    if let Some(pid) = launch(&line, &[], hs) {
                        self.eng.app_launched(now, pid, &command);
                    }
                }
                println!(
                    "compositor: ready, first frame on screen at {} ms uptime ({} ms after start)",
                    done / 1_000_000,
                    (done - self.start_ns) / 1_000_000
                );
                for command in core::mem::take(&mut self.autostart) {
                    let hs = self.grant(&command);
                    if let Some(pid) = launch(&command, &[], hs) {
                        println!("compositor: autostart {}", command);
                        self.eng.app_launched(done / 1_000_000, pid, &command);
                    }
                }
            }
        }
        if self.items[0].observed & signals::READABLE != 0 {
            // Bounded: at most 4 batches per iteration, the rest waits for the next one.
            for _ in 0..4 {
                match self.input.read(&mut self.evs[..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        self.decoder.feed(&mut self.eng, now, &self.evs[..n]);
                    }
                }
            }
            self.follow_kernel_cursor(now);
            self.place_cursor();
            if self.decoder.debug_chord && self.opts.debug_keys {
                println!("compositor: debug chord, crashing on purpose");
                panic!("debug chord");
            }
            self.decoder.debug_chord = false;
            if self.decoder.last_key_ns != 0 {
                self.perf.key_pending = Some((self.decoder.last_key_ns, self.eng.stats().commits));
                self.decoder.last_key_ns = 0;
            }
        }
        for k in 0..self.clients.len() {
            let obs = self.items.get(FIXED_ITEMS + k).map_or(0, |i| i.observed);
            if obs & signals::WRITABLE != 0 {
                self.clients[k].flush();
            }
            if obs & signals::READABLE != 0 {
                self.read_client(k, now);
            } else if obs & signals::PEER_CLOSED != 0 {
                self.clients[k].dead = true;
            }
        }
        if self.items[1].observed & signals::READABLE != 0 {
            self.accept();
        }
        if self
            .wall_item
            .and_then(|k| self.items.get(k))
            .is_some_and(|i| i.observed & signals::TERMINATED != 0)
        {
            let (done, next) = self.wall.take_done();
            for d in done.into_iter().chain(next) {
                self.wallpaper_done(d, now);
            }
        }
        if self
            .net_item
            .and_then(|k| self.items.get(k))
            .is_some_and(|i| i.observed & vibe_rt::net::Watch::SIGNAL != 0)
        {
            self.net_changed();
        }
        self.reap(now);
    }

    /// A present completed at `done` (ns): the pacer's phase and misses, pointer statistics.
    fn completed(&mut self, f: &InFlight, done: u64) {
        let mut missed = false;
        if let Some(p) = &mut self.pacer {
            match p.completed(done) {
                Completion::Missed => missed = true,
                Completion::Early => println!(
                    "compositor: a present completed long before a vertical sync could show \
                     it: frames start at once from now on"
                ),
                Completion::OnTime | Completion::Unknown => {}
            }
        }
        // Consecutive frames that both moved the pointer: the motion frame rate.
        let interval = match (f.motion, self.motion_done) {
            (Some(_), Some(prev)) if done - prev < 100_000_000 => Some(done - prev),
            _ => None,
        };
        self.motion_done = f.motion.map(|_| done);
        let cost = f.t2.saturating_sub(f.t0);
        let phase = self.probe.as_ref().and_then(|p| p.phase_at(done));
        if missed
            && phase.is_some()
            && let Some(v) = f.aim
        {
            println!(
                "compositor: perfpointer missed vsync: {} frame of {} pixels, cost {} us, \
                 started {} us before its sync (budget {} us), seen {} us after it",
                if f.heavy { "heavy" } else { "light" },
                f.pixels,
                cost / 1000,
                v.saturating_sub(f.t0) / 1000,
                f.budget / 1000,
                done.saturating_sub(v) / 1000
            );
        }
        let mut stats: [Option<&mut probe::PtrStats>; 2] = [
            Some(&mut self.perf.ptr),
            match (phase, self.probe.as_mut()) {
                (Some(k), Some(p)) => Some(&mut p.stats[k]),
                _ => None,
            },
        ];
        for s in stats.iter_mut().flatten() {
            s.frames += 1;
            s.misses += missed as u32;
            if let Some(m) = f.motion {
                s.latency(done.saturating_sub(m));
            }
            if let Some(i) = interval {
                s.motion_interval(i);
            }
            if let Some(t) = f.tap {
                s.tap(done.saturating_sub(t));
            }
            s.cost_max = s.cost_max.max(cost);
        }
    }

    /// `perfpointer`: hands the synthetic pointer's due events to the decoder, as input.
    fn probe_step(&mut self, now_ns: u64, now: u64) {
        let Some(p) = &mut self.probe else { return };
        self.probe_evs.clear();
        // The advanced clock, like the timer the probe's deadline arms.
        let finished = p.step(now_ns + self.late_ema, &mut self.probe_evs);
        if !self.probe_evs.is_empty() {
            self.decoder.feed(&mut self.eng, now, &self.probe_evs);
            if self.decoder.last_key_ns != 0 {
                self.perf.key_pending = Some((self.decoder.last_key_ns, self.eng.stats().commits));
                self.decoder.last_key_ns = 0;
            }
        }
        if finished {
            let mode = match (&self.pacer, self.opts.no_latch) {
                (None, _) => "no vertical sync",
                (Some(_), true) => "nolatch",
                (Some(_), false) => "late latching",
            };
            for (k, s) in p.stats.iter().enumerate() {
                println!(
                    "compositor: perfpointer {} ({}): {} frames, {}, longest frame {} us",
                    probe::PHASES[k],
                    mode,
                    s.frames,
                    s.text(),
                    s.cost_max / 1000
                );
            }
            println!("compositor: perfpointer done");
        }
    }

    /// Reads the network's state (re-arming the watch) and tells the engine.
    fn net_changed(&mut self) {
        let Some(w) = &self.net else { return };
        match w.interface() {
            Ok(i) => {
                use vibe_rt::abi::net as nabi;
                let f = i.raw.flags;
                let wired = (f & nabi::FLAG_WIRED_PRESENT != 0).then_some(f & nabi::FLAG_WIRED_LINK != 0);
                // The radio's own state (name, signal), when there is one: a cheap call.
                let wifi = (f & nabi::FLAG_WIFI_PRESENT != 0).then(|| {
                    use vibe_rt::abi::wifi as w;
                    let st = vibe_rt::wifi::status().unwrap_or_default();
                    let n = (st.ssid_len as usize).min(st.ssid.len());
                    vibe_wm::WifiState {
                        on: st.state != w::STATE_OFF && f & nabi::FLAG_WIFI_OFF == 0,
                        connected: st.state == w::STATE_CONNECTED,
                        joining: st.state == w::STATE_JOINING,
                        ssid: alloc::string::String::from_utf8_lossy(&st.ssid[..n]).into_owned(),
                        rssi: st.rssi,
                    }
                });
                self.eng.set_network(vibe_wm::NetStatus {
                    present: i.present && !i.disabled,
                    up: i.link_up && i.addr.is_some(),
                    wireless: i.wireless,
                    addr: i.addr.map(|(a, _)| a.0),
                    wired,
                    wifi,
                })
            }
            // A watch that cannot be read would fire forever: stop following the network.
            Err(_) => self.net = None,
        }
    }

    /// A wallpaper picture finished loading (or failed): to the engine, and to the log.
    fn wallpaper_done(&mut self, d: wallload::Done, now: u64) {
        let name = vibe_proto::wallpaper_picture(&d.path).unwrap_or(&d.path);
        match d.picture {
            Ok(s) => {
                let used = self.eng.wallpaper_loaded(now, &d.path, d.size, Some(s));
                println!(
                    "compositor: wallpaper {} ({} KiB) at {}x{} in {} ms{}",
                    name,
                    d.bytes / 1024,
                    d.size.w,
                    d.size.h,
                    d.ms,
                    if used { "" } else { ", no longer wanted" }
                );
            }
            Err(e) => {
                println!("compositor: warning: wallpaper {}: {}; showing the default", name, e);
                self.eng.wallpaper_loaded(now, &d.path, d.size, None);
            }
        }
    }

    fn read_client(&mut self, k: usize, now: u64) {
        for _ in 0..clients::READ_BUDGET {
            if !self.clients[k].readable() {
                return;
            }
            match self.clients[k].ch.read(&mut self.msg, &mut self.hs) {
                Ok(()) => {}
                Err(Error::SHOULD_WAIT) => return,
                Err(_) => {
                    // PEER_CLOSED (and drained) or a broken channel.
                    self.clients[k].dead = true;
                    return;
                }
            }
            let id = self.clients[k].id;
            self.raw.clear();
            self.raw.extend(self.hs.iter().map(|h| h.raw()));
            match Request::decode(&self.msg, &self.raw) {
                Ok(Request::AttachBuffer {
                    window,
                    buffer,
                    width,
                    height,
                    stride,
                }) => {
                    let (b, ok) = Buffer::attach(self.hs.remove(0), width, height, stride);
                    self.clients[k].buffers.push(b);
                    // An unusable buffer (not a VMO, smaller than declared) is made invalid so
                    // the engine rejects it (BadValue, then ReleaseBuffer closes our handle).
                    let (width, height, stride) = if ok {
                        (width, height, stride)
                    } else {
                        (0, 0, 0)
                    };
                    let req = Request::AttachBuffer {
                        window,
                        buffer,
                        width,
                        height,
                        stride,
                    };
                    let mem = Memory(&self.clients);
                    self.eng.client_request(now, id, req, &mem);
                }
                Ok(Request::VideoBuffer {
                    window,
                    index,
                    buffer,
                    width,
                    height,
                    offsets,
                    pitches,
                    bt709,
                    format,
                }) => {
                    let vmo = vibe_rt::vmo::Vmo::from_handle(self.hs.remove(0));
                    let c = &mut self.clients[k];
                    c.videos
                        .retain(|v| !(v.window == window && v.index == index));
                    // A format the display does not take is not kept (the engine answers
                    // `BadValue`).
                    if self.video_formats & vibe_proto::video_format_bit(format) != 0 {
                        c.videos.push(clients::VideoBuffer {
                            window,
                            index,
                            vmo,
                            width,
                            height,
                            offsets,
                            pitches,
                            bt709,
                            format,
                            map: None,
                        });
                    }
                    let req = Request::VideoBuffer {
                        window,
                        index,
                        buffer,
                        width,
                        height,
                        offsets,
                        pitches,
                        bt709,
                        format,
                    };
                    let mem = Memory(&self.clients);
                    self.eng.client_request(now, id, req, &mem);
                }
                Ok(Request::RemoteAudio) => {
                    // A channel to the remote desktop server's sound, when it runs.
                    let ch = self.mirror.as_mut().and_then(|m| m.audio_connector());
                    let raw = ch
                        .as_ref()
                        .map(|c| vibe_rt::handle::AsHandle::as_handle(c).raw());
                    let ev = vibe_proto::Event::RemoteAudio { channel: raw };
                    if ev.encode(&mut self.enc, &mut self.enc_h).is_ok() {
                        match ch {
                            Some(c) => self.clients[k].send_handle(&self.enc, c.into_handle()),
                            None => self.clients[k].send(&self.enc),
                        }
                    }
                }
                Ok(req) => {
                    if let Request::VideoStop { window } = req {
                        self.clients[k].videos.retain(|v| v.window != window);
                    }
                    if matches!(req, Request::Commit { .. }) {
                        self.clients[k].commits += 1;
                        if let Some(p) = &mut self.theme_probe {
                            p.waiting.retain(|c| *c != id);
                        }
                    }
                    if self.opts.perf
                        && let Request::SetSetting {
                            setting: vibe_proto::Setting::Dark(_),
                        } = req
                    {
                        let mut waiting = Vec::new();
                        for w in self.eng.windows() {
                            if !waiting.contains(&w.client) {
                                waiting.push(w.client);
                            }
                        }
                        self.theme_probe = Some(ThemeProbe {
                            t0: Instant::now().as_nanos(),
                            windows: waiting.len(),
                            waiting,
                            presenting: false,
                        });
                    }
                    let mem = Memory(&self.clients);
                    self.eng.client_request(now, id, req, &mem);
                }
                Err(_) => {
                    // Malformed: our handles close here; the engine reports and counts it.
                    self.hs.clear();
                    self.eng
                        .client_message(now, id, &[], &[], &vibe_wm::NoMemory);
                }
            }
            self.hs.clear();
        }
    }

    fn accept(&mut self) {
        for _ in 0..8 {
            let (ch, pid) = match self.listener.try_accept() {
                Ok(x) => x,
                Err(_) => return,
            };
            if self.clients.len() >= MAX_CLIENTS {
                println!("compositor: too many clients, refusing pid {}", pid);
                continue;
            }
            match self.eng.client_connected() {
                Some(id) => {
                    // The kernel stamps the connecting process: not something a client can claim.
                    self.eng.client_pid(id, pid);
                    self.clients.push(Client::new(id, ch, pid));
                }
                None => println!("compositor: engine refused pid {}", pid),
            }
        }
    }

    /// Drops dead clients (their windows close with the engine's animation).
    fn reap(&mut self, now: u64) {
        let mut k = 0;
        while k < self.clients.len() {
            if self.clients[k].dead {
                let c = self.clients.remove(k);
                self.eng.client_disconnected(now, c.id);
            } else {
                k += 1;
            }
        }
    }

    /// Client events, host actions, cursor.
    fn flush_outputs(&mut self, now: u64) {
        while let Some((id, ev)) = self.eng.next_event() {
            if ev.encode(&mut self.enc, &mut self.enc_h).is_err() {
                continue;
            }
            if let Some(c) = self.clients.iter_mut().find(|c| c.id == id) {
                c.send(&self.enc);
            }
        }
        while let Some(a) = self.eng.next_action() {
            match a {
                HostAction::ReleaseBuffer { client, buffer } => {
                    if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
                        c.release(buffer);
                    }
                }
                HostAction::Disconnect { client } => {
                    if let Some(c) = self.clients.iter_mut().find(|c| c.id == client) {
                        println!(
                            "compositor: disconnecting misbehaving client {} (pid {})",
                            client.0, c.pid
                        );
                        c.dead = true;
                    }
                }
                HostAction::Launch { command } => {
                    let hs = self.grant(&command);
                    if let Some(pid) = launch(&command, &[], hs) {
                        // Its windows then belong to that launcher entry (`single` apps).
                        self.eng.app_launched(now, pid, &command);
                    }
                }
                HostAction::LaunchWith { command, args } => {
                    // The entry's grants and identity; the engine's own arguments after it.
                    let hs = self.grant(&command);
                    if let Some(pid) = launch(&command, &args, hs) {
                        self.eng.app_launched(now, pid, &command);
                    }
                }
                HostAction::SettingChanged { setting } => {
                    if matches!(setting, vibe_proto::Setting::Scale(_)) {
                        self.log_display();
                    }
                    if matches!(
                        setting,
                        vibe_proto::Setting::Mirror(_) | vibe_proto::Setting::ScreenSide(_)
                    ) && !self.extra.is_empty()
                    {
                        self.arrange_screens();
                    }
                    self.store.changed(&setting, now)
                }
                HostAction::LoadWallpaper { path, size } => {
                    if let Some(d) = self.wall.request(path, size) {
                        self.wallpaper_done(d, now);
                    }
                }
                HostAction::NextWallpaper { current } => {
                    if let Some(next) = wallload::next_after(&current) {
                        self.eng.rotate_wallpaper(&next);
                    }
                }
                HostAction::SetResolution { width, height } => {
                    self.switch_mode(width, height, now);
                }
                HostAction::ReloadRemoteDesktop => self.reload_remote_desktop(),
                HostAction::WifiPower { on } => {
                    // The root resource reduced to network administration; the kernel returns
                    // at once (saving the choice and rejoining run in its own thread).
                    let r = self
                        .root
                        .as_ref()
                        .and_then(|root| root.duplicate(vibe_rt::wifi::ADMIN_RIGHTS).ok())
                        .map(|res| vibe_rt::wifi::set_power(&res, on));
                    match r {
                        Some(Ok(())) => println!("compositor: WiFi switched {}", if on { "on" } else { "off" }),
                        Some(Err(e)) => println!("compositor: warning: WiFi switch: {:?}", e),
                        None => println!("compositor: warning: WiFi switch: no network right"),
                    }
                    // The watch reports the outcome; read it now in case nothing changes.
                    self.net_changed();
                }
                HostAction::PowerOff | HostAction::Reboot => {
                    let reboot = matches!(a, HostAction::Reboot);
                    self.store.flush_now();
                    println!(
                        "compositor: {}",
                        if reboot { "reboot" } else { "power off" }
                    );
                    match &self.root {
                        Some(r) => {
                            let _ = sysinfo::poweroff(r, reboot);
                        }
                        None => println!("compositor: no root resource, cannot power off"),
                    }
                }
            }
        }
        // Clients that died while being written to.
        if self.clients.iter().any(|c| c.dead) {
            self.reap(now);
        }
        if let Some(c) = self.eng.take_cursor() {
            self.upload_cursor(c);
        }
        if self.opts.perf {
            self.perf_log();
        }
    }

    /// Logs the display mode and UI scale (startup line style; tests read it).
    fn log_display(&self) {
        let s = self.eng.screen_size();
        println!(
            "compositor: display {}x{} scale {} %",
            s.w,
            s.h,
            self.eng.scale().percent()
        );
    }

    /// Switches the display to `w × h` (asked for by the user through the settings): waits
    /// for an in-flight present, sets the mode, maps the new framebuffer (dropping the old
    /// mapping) and re-lays out the desktop; the pointer keeps its relative position. If the
    /// switch fails the desktop stays in its mode and clients are told so.
    fn switch_mode(&mut self, w: u32, h: u32, now: u64) {
        let old = self.eng.screen_size();
        if self.in_flight.take().is_some() {
            // The host may still be reading the old framebuffer.
            let _ = self.display.wait_present_done(Some(Instant::after(
                vibe_rt::time::Duration::from_millis(500),
            )));
        }
        let t0 = Instant::now().as_nanos();
        let r = self
            .display
            .set_mode(w, h)
            .and_then(|_| self.display.map_framebuffer());
        match r {
            Ok(fb) => {
                // The old mapping is unmapped here.
                self.fb = fb;
                if let Some(m) = self.mirror.as_mut() {
                    m.resized(self.fb.width(), self.fb.height());
                }
                // The display dropped the video planes with the old mode.
                self.video.clear();
                let size = Size::new(self.fb.width() as i32, self.fb.height() as i32);
                let p = self.eng.pointer();
                self.eng.resolution_changed(size);
                let (x, y) = (
                    (p.x as i64 * size.w as i64 / old.w.max(1) as i64) as i32,
                    (p.y as i64 * size.h as i64 / old.h.max(1) as i64) as i32,
                );
                // The other screens move with the primary's new size.
                if !self.extra.is_empty() {
                    self.arrange_screens();
                }
                self.eng.pointer_motion(now, x, y);
                let p = self.eng.pointer();
                if self.extra.is_empty() {
                    let _ = self.display.move_cursor(p.x, p.y);
                } else {
                    self.place_cursor();
                }
                println!(
                    "compositor: mode {}x{} in {} us",
                    size.w,
                    size.h,
                    (Instant::now().as_nanos() - t0) / 1000
                );
                self.log_display();
            }
            Err(e) => {
                println!(
                    "compositor: cannot switch to {}x{}: {:?}, staying at {}x{}",
                    w, h, e, old.w, old.h
                );
                if self.fb.mode_serial() != self.display.info().map_or(0, |i| i.mode_serial) {
                    // The mode changed but mapping failed: there is no way back; stay up
                    // with the old mapping (not shown) rather than crash.
                    println!("compositor: framebuffer lost after a mode switch");
                }
                self.eng.resolution_changed(old);
            }
        }
    }

    /// `wmlog`: prints the window list when it changed (after animations settle).
    fn log_windows(&mut self) {
        let (l, s) = (self.eng.launcher_open(), self.eng.switcher_open());
        let wins = self.eng.windows();
        if wins == self.wm_seen.0 && (l, s) == (self.wm_seen.1, self.wm_seen.2) {
            return;
        }
        println!(
            "compositor: windows {} launcher {} switcher {}",
            wins.len(),
            l as u8,
            s as u8
        );
        for w in &wins {
            let (f, c) = (w.frame, w.content);
            println!(
                "compositor: window c{}w{} {:?} frame {},{} {}x{} content {},{} {}x{} {:?}{}{}{}",
                w.client.0,
                w.id,
                w.title,
                f.x,
                f.y,
                f.w,
                f.h,
                c.x,
                c.y,
                c.w,
                c.h,
                w.mode,
                if w.minimized { " minimized" } else { "" },
                if w.focused { " focused" } else { "" },
                if w.mapped { "" } else { " unmapped" },
            );
        }
        self.wm_seen = (wins, l, s);
    }

    /// Places the other screens as the settings say: extended to one side of the primary (in
    /// order, aligned on the shared edge), or mirrored (the desktop is the primary alone and its
    /// picture is copied onto them, scaled to fit). Repaints everything.
    fn arrange_screens(&mut self) {
        let (mirror, side) = self.eng.screen_arrangement();
        let p = self.eng.screen_size();
        let (mut along, rects): (i32, Vec<vibe_gfx::Rect>) = (0, Vec::new());
        let mut rects = rects;
        for s in &mut self.extra {
            let (w, h) = (s.at.w, s.at.h);
            s.at = match side {
                vibe_proto::SCREEN_LEFT => {
                    along += w;
                    vibe_gfx::Rect::new(-along, 0, w, h)
                }
                vibe_proto::SCREEN_ABOVE => {
                    along += h;
                    vibe_gfx::Rect::new(0, -along, w, h)
                }
                vibe_proto::SCREEN_BELOW => {
                    let r = vibe_gfx::Rect::new(0, p.h + along, w, h);
                    along += h;
                    r
                }
                _ => {
                    let r = vibe_gfx::Rect::new(p.w + along, 0, w, h);
                    along += w;
                    r
                }
            };
            rects.push(s.at);
        }
        if mirror {
            self.eng.set_outputs(&[]);
            // The borders around a picture of another shape: cleared once.
            for s in &mut self.extra {
                s.fb.pixels().fill(0xff00_0000);
            }
            self.cursor_on = 0;
        } else {
            self.eng.set_outputs(&rects);
        }
        for s in &self.extra {
            println!(
                "compositor: another screen, {}x{}, {}",
                s.at.w,
                s.at.h,
                if mirror {
                    alloc::string::String::from("mirroring the primary one")
                } else {
                    alloc::format!("at ({}, {})", s.at.x, s.at.y)
                }
            );
        }
        self.eng.damage_all();
        self.place_cursor();
    }

    /// Mirrored screens: the primary's damaged pixels copied onto each, scaled (nearest pixel)
    /// to fit and centred, then presented.
    fn mirror_screens(&mut self, damage: &vibe_gfx::Region) {
        let src = self.eng.screen_size();
        let (sw, sstride) = (self.fb.width() as i32, self.fb.stride());
        for s in &mut self.extra {
            if core::mem::take(&mut s.pending) {
                let _ = s.display.wait_present_done(Some(Instant::after(
                    vibe_rt::time::Duration::from_millis(100),
                )));
            }
            let (m, ox, oy) = mirror_fit(src, s.at.w, s.at.h);
            let (dw, dstride) = (s.fb.width() as i32, s.fb.stride());
            let dst = s.fb.pixels();
            let from = self.fb.pixels();
            let mut rects = Vec::new();
            for r in damage.iter() {
                // The destination pixels whose source falls in `r`.
                let x0 = ox + r.x * m / 4096;
                let y0 = oy + r.y * m / 4096;
                let x1 = (ox + (r.right() * m + 4095) / 4096).min(ox + src.w * m / 4096).min(dw);
                let y1 = (oy + (r.bottom() * m + 4095) / 4096).min(oy + src.h * m / 4096).min(s.at.h);
                if x1 <= x0 || y1 <= y0 {
                    continue;
                }
                for y in y0..y1 {
                    let sy = ((y - oy) * 4096 / m).clamp(0, src.h - 1) as usize;
                    let srow = &from[sy * sstride..][..sw as usize];
                    let drow = &mut dst[y as usize * dstride..][..dw as usize];
                    for x in x0..x1 {
                        let sx = ((x - ox) * 4096 / m).clamp(0, src.w - 1) as usize;
                        drow[x as usize] = srow[sx];
                    }
                }
                rects.push(display::Rect::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32));
            }
            if !rects.is_empty() {
                match s.display.present(&rects) {
                    Ok(_) => s.pending = true,
                    Err(e) => println!("compositor: present on a mirrored screen failed: {:?}", e),
                }
            }
        }
    }

    /// The display screen `k` is (0: the primary).
    fn screen_display(&self, k: usize) -> &Display {
        if k == 0 { &self.display } else { &self.extra[k - 1].display }
    }

    /// With several screens: the hardware cursor on the screen under the pointer (moved there,
    /// with its image, and hidden on the one it left), at the pointer's place on it.
    fn place_cursor(&mut self) {
        if self.extra.is_empty() || self.opts.sw_cursor {
            return;
        }
        let p = self.eng.pointer();
        if self.eng.screen_arrangement().0 {
            // Mirrored: the cursor on every screen, where the picture shows the pointer.
            let _ = self.display.move_cursor(p.x, p.y);
            let src = self.eng.screen_size();
            for s in &self.extra {
                let (m, ox, oy) = mirror_fit(src, s.at.w, s.at.h);
                let _ = s.display.move_cursor(ox + p.x * m / 4096, oy + p.y * m / 4096);
            }
            return;
        }
        let k = self
            .extra
            .iter()
            .position(|s| s.at.contains(p))
            .map_or(0, |i| i + 1);
        let origin = if k == 0 { vibe_gfx::Point::new(0, 0) } else { self.extra[k - 1].at.origin() };
        if k != self.cursor_on {
            let _ = self.screen_display(self.cursor_on).hide_cursor();
            self.cursor_on = k;
            if let Some((hx, hy)) = self.cursor_hot {
                let _ = self.screen_display(k).move_cursor(p.x - origin.x, p.y - origin.y);
                let _ = self.screen_display(k).set_cursor(&self.cursor[..], hx, hy);
            }
        }
        let _ = self.screen_display(k).move_cursor(p.x - origin.x, p.y - origin.y);
    }

    fn upload_cursor(&mut self, kind: Option<vibe_wm::CursorKind>) {
        if self.opts.sw_cursor {
            return;
        }
        let Some(kind) = kind else {
            self.cursor_hot = None;
            let _ = self.screen_display(self.cursor_on).hide_cursor();
            return;
        };
        let img = self.eng.cursor_image(kind);
        let n = display::CURSOR_SIZE as usize;
        self.cursor.fill(0);
        let (w, h) = (
            img.width.clamp(0, n as i32) as usize,
            img.height.clamp(0, n as i32) as usize,
        );
        for y in 0..h {
            let src = &img.pixels[y * img.width as usize..][..w];
            self.cursor[y * n..y * n + w].copy_from_slice(src);
        }
        let hx = img.hotspot.x.clamp(0, n as i32 - 1) as u32;
        let hy = img.hotspot.y.clamp(0, n as i32 - 1) as u32;
        self.cursor_hot = Some((hx, hy));
        if self.eng.screen_arrangement().0 {
            for s in &self.extra {
                let _ = s.display.set_cursor(&self.cursor[..], hx, hy);
            }
        }
        if let Err(e) = self.screen_display(self.cursor_on).set_cursor(&self.cursor[..], hx, hy) {
            println!("compositor: set_cursor: {:?}", e);
        }
        if let Some(m) = self.mirror.as_mut() {
            m.cursor(&self.cursor[..], n as u32, n as u32, (hx, hy));
        }
    }

    /// Starts or stops the remote desktop server as its settings file says.
    fn reload_remote_desktop(&mut self) {
        let on = mirror::enabled();
        match (&self.mirror, on) {
            (None, true) => {
                self.mirror = mirror::Mirror::start(self.fb.width(), self.fb.height());
            }
            (Some(_), false) => {
                // Our end closing tells the server to go.
                self.mirror = None;
                println!("compositor: remote desktop server stopped");
            }
            _ => {}
        }
    }

    /// What the remote desktop server asked for: a full copy, input, the clipboard.
    fn mirror_asked(&mut self) {
        let Some(m) = self.mirror.as_mut() else { return };
        let asked = m.take();
        if m.is_gone() {
            println!("compositor: the remote desktop server exited");
            self.mirror = None;
            return;
        }
        for a in asked {
            match a {
                mirror::Asked::Full => {
                    let (w, h, stride) = (self.fb.width(), self.fb.height(), self.fb.stride());
                    if let Some(m) = self.mirror.as_mut() {
                        m.presented(self.fb.pixels(), stride, &[(0, 0, w, h)], &mut self.eng);
                    }
                    let kind = self.eng.cursor();
                    self.upload_cursor(kind);
                }
                mirror::Asked::Update => {
                    // With a frame on its way the engine is ahead of the framebuffer: that
                    // frame's present sends the update.
                    let stride = self.fb.stride();
                    if let Some(m) = self.mirror.as_mut()
                        && !self.eng.wants_frame()
                    {
                        m.update(self.fb.pixels(), stride, &mut self.eng);
                    }
                }
                mirror::Asked::Input(evs) => {
                    let (_, now) = self.now();
                    self.decoder.feed(&mut self.eng, now, &evs);
                    // The kernel moves the hardware cursor from real devices only.
                    if !self.opts.sw_cursor {
                        let p = self.eng.pointer();
                        let _ = self.display.move_cursor(p.x, p.y);
                    }
                }
                mirror::Asked::Clipboard(t) => {
                    self.eng.set_clipboard(t);
                    let seq = self.eng.clipboard().1;
                    if let Some(m) = self.mirror.as_mut() {
                        m.clipboard_from_client(seq);
                    }
                }
            }
        }
    }

    fn perf_log(&mut self) {
        let now = Instant::now().as_nanos();
        let p = &mut self.perf;
        if p.frames == 0 {
            p.window_start = now;
            return;
        }
        let dt = now.saturating_sub(p.window_start);
        if dt < 2_000_000_000 {
            return;
        }
        let f = p.frames as u64;
        let (lat_avg, lat_max) = if p.key_lat.is_empty() {
            (0, 0)
        } else {
            (
                p.key_lat.iter().sum::<u64>() / p.key_lat.len() as u64,
                p.key_lat.iter().copied().max().unwrap_or(0),
            )
        };
        let pacing = match &self.pacer {
            Some(p) => alloc::format!(
                ", vsync {} us budget {} us",
                p.period_ns() / 1000,
                p.budget_ns() / 1000
            ),
            None => alloc::string::String::new(),
        };
        let ptr = p.ptr.text();
        println!(
            "compositor: perf {} frames in {} ms ({} fps), render avg {} us max {} us, present {} us, {} KPix/frame, key-to-photon {} x avg {} us max {} us, {}{}",
            f,
            dt / 1_000_000,
            f * 1_000_000_000 / dt,
            p.render_ns / f / 1000,
            p.render_max / 1000,
            p.present_ns / f / 1000,
            p.pixels / f / 1000,
            p.key_lat.len(),
            lat_avg / 1000,
            lat_max / 1000,
            ptr,
            pacing
        );
        *p = Perf {
            window_start: now,
            ..Perf::default()
        };
    }
}

// The `process`/`network` grants (BASIC plus these rights) never carry the secret store's.
const _: () = {
    use vibe_rt::abi::rights;
    assert!(
        (rights::BASIC | rights::OPEN_PROCESS | rights::NET_ADMIN | rights::MEDIA)
            & rights::SECRETS
            == 0
    );
};

impl Compositor {
    /// The startup handles `apps.conf` grants `command`: a duplicate of the root resource
    /// reduced to what `process`/`network` need (never power off), for `secrets` a separate
    /// duplicate with exactly `BASIC | SECRETS` (so no other right travels with it into the
    /// terminal and the program it runs), and for `services` a write-only duplicate of
    /// init's service-control channel. None for other commands.
    fn grant(&self, command: &str) -> Vec<Handle> {
        use vibe_rt::abi::rights;
        let mut out = Vec::new();
        let Some(g) = self.grants.iter().find(|g| g.command == command) else {
            return out;
        };
        let mut r = 0;
        if g.caps & options::caps::PROCESS != 0 {
            r |= rights::OPEN_PROCESS;
        }
        if g.caps & options::caps::NETWORK != 0 {
            r |= rights::NET_ADMIN;
        }
        if g.caps & options::caps::MEDIA != 0 {
            r |= rights::MEDIA;
        }
        if r != 0
            && let Some(h) = self
                .root
                .as_ref()
                .and_then(|root| root.duplicate(rights::BASIC | r).ok())
        {
            out.push(h);
        }
        if g.caps & options::caps::SECRETS != 0
            && let Some(h) = self
                .root
                .as_ref()
                .and_then(|root| root.duplicate(vibe_rt::secret::LAUNCH_RIGHTS).ok())
        {
            out.push(h);
        }
        if g.caps & options::caps::SERVICES != 0
            && let Some(h) = self
                .services
                .as_ref()
                .and_then(|s| vibe_rt::initctl::duplicate_for_app(s).ok())
        {
            out.push(h);
        }
        out
    }
}

/// Starts an app: `command` is a path followed by whitespace-separated arguments; `caps` are
/// passed as startup handles.
/// Starts `command`; returns its process id.
fn launch(command: &str, extra: &[alloc::string::String], caps: Vec<Handle>) -> Option<u64> {
    let mut it = command.split_whitespace();
    let path = it.next()?;
    let t = Instant::now().as_nanos();
    let mut cmd = Command::new(path).args(it).args(extra.iter().map(|s| s.as_str()));
    for h in caps {
        cmd = cmd.handle(h);
    }
    match cmd.spawn() {
        // The child runs on its own; dropping our handle does not stop it.
        Ok(p) => {
            println!(
                "compositor: launched {} (pid {}) at {} ms",
                command,
                p.pid(),
                t / 1_000_000
            );
            Some(p.pid())
        }
        Err(e) => {
            println!("compositor: cannot launch {}: {:?}", command, e);
            None
        }
    }
}

/// How the primary screen's `src` picture fits a `w` x `h` screen when mirrored: the scale in
/// 1/4096 (never above 1:1 one way and fitting both ways) and the offset that centres it.
fn mirror_fit(src: Size, w: i32, h: i32) -> (i32, i32, i32) {
    let m = (w * 4096 / src.w.max(1)).min(h * 4096 / src.h.max(1)).max(1);
    (m, (w - src.w * m / 4096) / 2, (h - src.h * m / 4096) / 2)
}

/// The picture formats the display's video plane takes from clients, as the protocol's
/// `vibe_proto::video_format_bit` (the kernel's `DisplayInfo::video_caps` numbers its formats
/// differently): the video formats only, not the ARGB the compositor's own window animations
/// use ([`anim_planes`]). A kernel that reports a plane without formats predates them: its
/// plane takes I420.
fn video_formats(info: &vibe_rt::abi::DisplayInfo) -> u32 {
    use vibe_rt::abi::display as d;
    if info.flags & d::FLAG_VIDEO_PLANE == 0 {
        return 0;
    }
    let caps = info.video_caps & 0xFFFF;
    if caps == 0 {
        return vibe_proto::video_format_bit(vibe_proto::VIDEO_I420);
    }
    [
        (d::VIDEO_I420, vibe_proto::VIDEO_I420),
        (d::VIDEO_SAND8, vibe_proto::VIDEO_SAND8),
        (d::VIDEO_SAND10, vibe_proto::VIDEO_SAND10),
        (d::VIDEO_NV12, vibe_proto::VIDEO_NV12),
    ]
    .iter()
    .filter(|(kernel, _)| caps & d::video_format_bit(*kernel) != 0)
    .fold(0, |f, (_, proto)| f | vibe_proto::video_format_bit(*proto))
}

/// The display shows ARGB pictures over the framebuffer (`display::VIDEO_ABOVE`): windows can
/// animate on its planes.
fn anim_planes(info: &vibe_rt::abi::DisplayInfo) -> bool {
    use vibe_rt::abi::display as d;
    info.flags & d::FLAG_VIDEO_PLANE != 0
        && info.video_caps & d::video_format_bit(d::VIDEO_ARGB) != 0
}
