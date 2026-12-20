//! A small display on the Raspberry Pi's header, driven over SPI0: the 3.5" 480x320 ILI9486
//! board with an XPT2046 touch controller (Linux's `waveshare35a`), turned on by the
//! `spilcd=` boot option (`vibe_lcd::options`). The panel is then the display: the HDMI
//! drivers are not probed. Experimental: written from Linux's overlay and drivers and the
//! datasheets; colours, orientation and touch calibration have options for boards that differ.
//!
//! The desktop draws into a framebuffer in RAM as with any display. A present converts the
//! damaged pixels at once into a staging copy in the panel's own format (RGB565, two bytes a
//! pixel) and notes the areas ([`vibe_lcd::damage`]); the `spilcd` thread sends them (a window,
//! then the rows in transfers of at most [`CHUNK`] bytes) and only then reports the present
//! done, so the compositor's pacing follows the bus. Presents made while it sends add to the
//! areas: one batch picks them all up. The thread resets and starts the panel before its first
//! batch, so the boot does not wait for the panel's 400 ms of start-up.
//!
//! Touch (`spilcd_touch` thread): the pen interrupt's falling edge (GPIO 17) wakes it; while the
//! line stays low it reads a burst of conversions every [`TOUCH_PERIOD`] (the one timer, and
//! only while pressed) and publishes an absolute pointer with the left button held, in screen
//! pixels (`vibe_lcd::touch`: filtering, pressure, calibration); two readings of the line high
//! end the touch. A line low with no usable reading for [`STUCK_MISSES`] readings (no touch
//! controller answering) is waited out until it goes high, so it cannot keep the thread
//! reading.
//!
//! The panel and the touch controller share the bus (CE0, CE1); the pixel transfers are cut in
//! [`CHUNK`]s so a touch reading waits for one at most. SPI0's pins and the board's three GPIO
//! lines are the driver's: programs' `SPI_OPEN` of bus 0 and `GPIO_OPEN` of them are refused.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use vibe_lcd::damage::Damage;
use vibe_lcd::options::{Options, Pins, TOUCH_HZ, TouchOptions};
use vibe_lcd::panel::{self, Step, Wiring};
use vibe_lcd::touch;

use super::bcm2835_gpio::{self as gpio, Function, Pull};
use super::bcm2835_spi::{self as spi, Setup, Spi};
use super::display::{self, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect};
use super::input::{self, AbsInfo, DeviceKind, InputDeviceInfo, InputEvent, ev};
use super::observer::{Observer, ObserverSlot};
use crate::drivers::bcm2835_clk;
use crate::sched;
use crate::sync::{Event, Mutex, WaitQueue};
use crate::{bootargs, info, warn};

/// Bytes of pixels per SPI transfer: 8 ms at 16 MHz, the longest a touch reading waits.
pub const CHUNK: usize = 16 * 1024;
/// The bus clock of the diagnostic mode: slow enough for any wiring.
const DIAG_HZ: u32 = 4_000_000;
/// How long each diagnostic trial stays on screen.
const DIAG_HOLD: Duration = Duration::from_secs(8);
/// How often a pressed screen is read.
pub const TOUCH_PERIOD: Duration = Duration::from_millis(12);
/// Readings in a row without a usable one, before any press, after which the pen line is taken
/// as stuck low (about 0.6 s).
const STUCK_MISSES: u32 = 50;

pub struct SpiLcd {
    opts: Options,
    pins: Pins,
    bus: &'static Spi,
    /// The core clock the bus divides, its maximum: the panel's clock never exceeds `mhz=`.
    core_hz: Option<u32>,
    fb: Arc<Framebuffer>,
    mode: ModeInfo,
    state: Mutex<State>,
    /// The last present's number, and the last one on the panel.
    submitted: AtomicU64,
    presented: AtomicU64,
    /// Areas are waiting.
    wake: Event,
    /// A batch went out.
    idle: WaitQueue,
    observer: ObserverSlot,
    /// A transfer failed (logged once).
    failed: AtomicBool,
}

struct State {
    /// The picture in the panel's format, `width * 2` bytes a row.
    staging: Vec<u8>,
    damage: Damage,
    /// The newest present whose pixels are in `staging`.
    seq: u64,
    /// One framebuffer row, copied out of the shared pages before conversion.
    row: Vec<u32>,
}

/// Late-init stage `display`, first: the panel `spilcd=` names, as the display. False without
/// the option, or when it cannot be had (each reason logged).
pub fn probe() -> bool {
    let Some(v) = bootargs::value("spilcd") else {
        return false;
    };
    let opts = match Options::parse(v) {
        Ok(o) => o,
        Err(e) => {
            warn!("spilcd: {:?} in spilcd={}: the panel is not used", e, v);
            return false;
        }
    };
    if !gpio::present() {
        warn!("spilcd: no Raspberry Pi GPIO controller");
        return false;
    }
    let Some(bus) = spi::get(0) else {
        warn!("spilcd: no SPI0 in the device tree");
        return false;
    };
    let (w, h) = opts.size();
    let Some(fb) = Framebuffer::new(w, h, PixelFormat::Xrgb8888) else {
        warn!("spilcd: no memory for a {}x{} framebuffer", w, h);
        return false;
    };
    let pins = opts.model.pins();
    let Some(sp) = spi::pins(0) else { return false };
    if let Err(e) = gpio::take_for_bus(sp.data, sp.function) {
        warn!("spilcd: SPI0's pins are taken ({:?})", e);
        return false;
    }
    // Levels first, then the direction: no glitch on reset.
    gpio::write(pins.reset, true);
    gpio::write(pins.dc, true);
    gpio::set_function(pins.reset..=pins.reset, Function::Output);
    gpio::set_function(pins.dc..=pins.dc, Function::Output);
    gpio::set_function(pins.pen..=pins.pen, Function::Input);
    gpio::set_pull(pins.pen..=pins.pen, Pull::Up);

    let mode = fb.mode();
    let lcd = crate::drivers::virtio::leak(SpiLcd {
        opts,
        pins,
        bus,
        core_hz: bcm2835_clk::core_clock_max_hz(),
        fb: Arc::new(fb),
        mode,
        state: Mutex::new(State {
            staging: vec![0; (w * h * 2) as usize],
            damage: Damage::new(),
            seq: 0,
            row: vec![0; w as usize],
        }),
        submitted: AtomicU64::new(0),
        presented: AtomicU64::new(0),
        wake: Event::new(),
        idle: WaitQueue::new(),
        observer: ObserverSlot::new(),
        failed: AtomicBool::new(false),
    });
    if sched::spawn("spilcd", move || lcd.run()).is_err() {
        warn!("spilcd: cannot start its thread");
        return false;
    }
    let hz = lcd
        .core_hz
        .map_or(Spi::actual_hz(opts.hz), |c| spi::clock_at(c, opts.hz));
    info!(
        "spilcd: {} {}x{}, rotate {}, address mode {:#04x}, SPI0 at {} kHz{}",
        opts.model.name(),
        w,
        h,
        opts.rotate,
        opts.madctl(),
        hz / 1000,
        if opts.touch.is_some() { ", touch" } else { "" }
    );
    let registered = display::register(lcd);
    if let Some(t) = opts.touch {
        start_touch(lcd, t);
    }
    registered
}

impl SpiLcd {
    fn setup(&self, cs: u8, hz: u32) -> Setup {
        Setup {
            hz,
            mode: 0,
            cs_high: false,
            cs,
            core_hz: self.core_hz,
        }
    }

    fn send(&self, buf: Vec<u8>) -> Vec<u8> {
        self.send_at(self.opts.hz, buf)
    }

    fn send_at(&self, hz: u32, buf: Vec<u8>) -> Vec<u8> {
        let setup = self.setup(self.pins.panel_cs, hz);
        let len = buf.len();
        match self.bus.write(setup, buf) {
            Ok(b) => b,
            Err(()) => {
                if !self.failed.swap(true, Ordering::AcqRel) {
                    warn!("spilcd: an SPI transfer of {} bytes did not finish", len);
                }
                Vec::new()
            }
        }
    }

    /// A command word (data/command low), then its parameters as words.
    fn command(&self, cmd: u8, params: &[u8]) {
        self.command_with(panel::LINUX, self.opts.hz, cmd, params);
    }

    fn command_with(&self, w: Wiring, hz: u32, cmd: u8, params: &[u8]) {
        let mut v = Vec::new();
        panel::words_in(w, &[cmd], &mut v);
        gpio::write(self.pins.dc, w.dc_high_cmd);
        self.send_at(hz, v);
        gpio::write(self.pins.dc, !w.dc_high_cmd);
        if !params.is_empty() {
            let mut v = Vec::new();
            panel::words_in(w, params, &mut v);
            self.send_at(hz, v);
        }
    }

    /// The hardware reset and the start-up sequence.
    fn start(&self, w: Wiring, hz: u32) {
        let active = w.reset_high;
        gpio::write(self.pins.reset, !active);
        sched::sleep(Duration::from_millis(5));
        gpio::write(self.pins.reset, active);
        sched::sleep(Duration::from_millis(20));
        gpio::write(self.pins.reset, !active);
        sched::sleep(Duration::from_millis(120));
        for s in panel::INIT {
            match *s {
                Step::Cmd(c, p) => self.command_with(w, hz, c, p),
                Step::AddressMode => {
                    self.command_with(w, hz, panel::cmd::ADDRESS_MODE, &[self.opts.madctl()])
                }
                Step::Delay(ms) => sched::sleep(Duration::from_millis(ms as u64)),
            }
        }
    }

    /// `diag`: every wiring variant in turn, forever; trial `n` draws `n` bars and stays
    /// [`DIAG_HOLD`].
    fn diag(&self) -> ! {
        let (w, h) = (self.mode.width, self.mode.height);
        loop {
            for (i, &wiring) in panel::DIAG.iter().enumerate() {
                let n = i as u32 + 1;
                info!(
                    "spilcd: diag trial {} of {} ({} bars): {:?}",
                    n,
                    panel::DIAG.len(),
                    n,
                    wiring
                );
                self.start(wiring, DIAG_HZ);
                let (cols, rows) = panel::window(vibe_lcd::Rect::new(0, 0, w, h));
                self.command_with(wiring, DIAG_HZ, panel::cmd::COLUMN_ADDRESS, &cols);
                self.command_with(wiring, DIAG_HZ, panel::cmd::PAGE_ADDRESS, &rows);
                self.command_with(wiring, DIAG_HZ, panel::cmd::MEMORY_WRITE, &[]);
                let row = panel::bars_row(wiring, n, w);
                let per = (CHUNK / row.len()).max(1) as u32;
                let mut y = 0;
                while y < h {
                    let k = per.min(h - y);
                    let mut buf = Vec::with_capacity(row.len() * k as usize);
                    for _ in 0..k {
                        buf.extend_from_slice(&row);
                    }
                    self.send_at(DIAG_HZ, buf);
                    y += k;
                }
                sched::sleep(DIAG_HOLD);
            }
        }
    }

    fn run(&'static self) {
        if self.opts.diag {
            self.diag();
        }
        bcm2835_clk::hold_max();
        self.start(panel::LINUX, self.opts.hz);
        // The panel's memory holds noise after a reset: the whole picture goes first.
        self.state
            .lock()
            .damage
            .add(vibe_lcd::Rect::new(0, 0, self.mode.width, self.mode.height));
        bcm2835_clk::release_max();
        info!("spilcd: panel started");
        let mut buf = Vec::with_capacity(CHUNK);
        loop {
            self.wake.reset();
            let (damage, seq) = {
                let mut st = self.state.lock();
                (st.damage.take(), st.seq)
            };
            if damage.is_empty() {
                self.wake.wait();
                continue;
            }
            bcm2835_clk::hold_max();
            for r in damage.rects() {
                buf = self.send_rect(*r, buf);
            }
            bcm2835_clk::release_max();
            self.presented.fetch_max(seq, Ordering::AcqRel);
            self.idle.wake_all();
            self.observer.notify();
        }
    }

    /// Opens a window on `r` and sends its rows from the staging copy.
    fn send_rect(&self, r: vibe_lcd::Rect, mut buf: Vec<u8>) -> Vec<u8> {
        let (cols, rows) = panel::window(r);
        self.command(panel::cmd::COLUMN_ADDRESS, &cols);
        self.command(panel::cmd::PAGE_ADDRESS, &rows);
        self.command(panel::cmd::MEMORY_WRITE, &[]);
        let row_bytes = r.w as usize * 2;
        let pitch = self.mode.width as usize * 2;
        let rows_per_chunk = (CHUNK / row_bytes).max(1);
        let mut y = r.y;
        while y < r.bottom() {
            let n = (r.bottom() - y).min(rows_per_chunk as u32);
            buf.clear();
            {
                let st = self.state.lock();
                for yy in y..y + n {
                    let off = yy as usize * pitch + r.x as usize * 2;
                    buf.extend_from_slice(&st.staging[off..off + row_bytes]);
                }
            }
            buf = self.send(buf);
            y += n;
        }
        buf
    }
}

impl DisplayDevice for SpiLcd {
    fn name(&self) -> &'static str {
        "spi-lcd"
    }

    fn has_hw_cursor(&self) -> bool {
        false
    }

    fn fixed_mode(&self) -> bool {
        true
    }

    fn mode(&self) -> ModeInfo {
        self.mode
    }

    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.fb.clone()
    }

    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        let m = self.mode;
        let mut st = self.state.lock();
        let State {
            staging,
            damage: dmg,
            seq,
            row,
        } = &mut *st;
        let mut any = false;
        let px = self.fb.as_ptr() as *const u32;
        let pitch_px = (m.stride / 4) as usize;
        for r in damage.iter().filter_map(|r| r.clip(m.width, m.height)) {
            any = true;
            for y in r.y..r.bottom() {
                let src = y as usize * pitch_px + r.x as usize;
                // SAFETY: `r` is clipped to the mode, so the row lies inside the framebuffer
                // (`stride * height` bytes); `row` has room for a whole row. The pages are
                // shared with the compositor: copied out first, never referenced in place.
                unsafe {
                    core::ptr::copy_nonoverlapping(px.add(src), row.as_mut_ptr(), r.w as usize)
                };
                let off = (y * m.width + r.x) as usize * 2;
                panel::pack_row(
                    &row[..r.w as usize],
                    &mut staging[off..off + r.w as usize * 2],
                );
            }
            dmg.add(vibe_lcd::Rect::new(r.x, r.y, r.w, r.h));
        }
        if !any {
            return Ok(self.submitted.load(Ordering::Acquire));
        }
        let s = self.submitted.fetch_add(1, Ordering::AcqRel) + 1;
        *seq = s;
        drop(st);
        self.wake.set();
        Ok(s)
    }

    fn presented_seq(&self) -> u64 {
        self.presented.load(Ordering::Acquire)
    }

    fn wait_presented(&self) {
        self.idle.wait_until(|| {
            self.presented.load(Ordering::Acquire) >= self.submitted.load(Ordering::Acquire)
        });
    }

    fn set_cursor(&self, _image: &[u32], _hot_x: u32, _hot_y: u32) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }

    fn hide_cursor(&self) -> Result<(), DisplayError> {
        Ok(())
    }

    fn move_cursor(&self, _x: u32, _y: u32) -> Result<(), DisplayError> {
        Ok(())
    }

    fn set_mode(&self, _width: u32, _height: u32) -> Result<ModeInfo, DisplayError> {
        Err(DisplayError::Unsupported)
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        None
    }

    fn set_observer(&self, obs: Option<Observer>) {
        self.observer.set(obs);
    }
}

// ---- touch ------------------------------------------------------------------------------------

struct Touch {
    lcd: &'static SpiLcd,
    opts: TouchOptions,
    device: u8,
    pen: Event,
    stuck_logged: AtomicBool,
}

fn start_touch(lcd: &'static SpiLcd, opts: TouchOptions) {
    let (w, h) = (lcd.mode.width, lcd.mode.height);
    let axis = |size: u32| {
        Some(AbsInfo {
            min: 0,
            max: size as i32 - 1,
            fuzz: 0,
            flat: 0,
            res: 0,
        })
    };
    let device = input::register_device(InputDeviceInfo {
        id: 0,
        kind: DeviceKind::Tablet,
        name: String::from("XPT2046 touch screen"),
        abs: [axis(w), axis(h)],
        keys: 1,
        // BUS_SPI.
        ids: (0x1c, 0, 0, 0),
    });
    let t = crate::drivers::virtio::leak(Touch {
        lcd,
        opts,
        device,
        pen: Event::new(),
        stuck_logged: AtomicBool::new(false),
    });
    let pin = lcd.pins.pen;
    gpio::set_kernel_event(pin, Some(&t.pen));
    if !gpio::set_edges(pin, false, true) {
        gpio::set_kernel_event(pin, None);
        warn!("spilcd: no GPIO interrupt: touch off");
        return;
    }
    if sched::spawn("spilcd_touch", move || t.run()).is_err() {
        warn!("spilcd: cannot start the touch thread");
    }
}

impl Touch {
    fn pressed(&self) -> bool {
        !gpio::level(self.lcd.pins.pen)
    }

    fn publish(&self, evs: &[(u16, u16, i32, i32)]) {
        let now = crate::time::now_ns();
        let mut batch = [InputEvent::default(); 5];
        for (slot, &(ty, code, value, raw)) in batch.iter_mut().zip(evs) {
            *slot = InputEvent {
                time_ns: now,
                device: self.device,
                kind: DeviceKind::Tablet as u8,
                ev_type: ty,
                code,
                _reserved: 0,
                value,
                raw,
            };
        }
        input::publish(&batch[..evs.len().min(batch.len())]);
    }

    /// The pen line stayed low with no reading (no touch controller answering, a line held
    /// low): no more readings until it goes high, then edges as before.
    fn wait_line_high(&self) {
        let pin = self.lcd.pins.pen;
        if !self.stuck_logged.swap(true, Ordering::AcqRel) {
            warn!(
                "spilcd: the pen line (GPIO {}) stays low without a touch reading: touch waits for it to go high",
                pin
            );
        }
        gpio::set_edges(pin, true, false);
        self.pen.reset();
        if self.pressed() {
            self.pen.wait();
        }
        gpio::set_edges(pin, false, true);
    }

    fn run(&self) {
        let lcd = self.lcd;
        let setup = lcd.setup(lcd.pins.touch_cs, TOUCH_HZ);
        let (w, h) = (lcd.mode.width, lcd.mode.height);
        loop {
            self.pen.reset();
            if !self.pressed() {
                self.pen.wait();
                continue;
            }
            let mut down = false;
            let mut released = 0;
            let mut misses = 0;
            while released < 2 {
                match lcd
                    .bus
                    .transfer(setup, touch::burst())
                    .map_err(|_| None)
                    .and_then(|rx| touch::reading(&rx).map_err(Some))
                {
                    // A reading taken as the finger left is not trusted.
                    Ok(raw) if self.pressed() => {
                        misses = 0;
                        let (x, y) = self.opts.cal.map(raw, w, h);
                        if self.opts.log {
                            info!(
                                "spilcd: touch x {} y {} pressure {} -> {},{}",
                                raw.x, raw.y, raw.pressure, x, y
                            );
                        }
                        let syn = (ev::EV_SYN, ev::SYN_REPORT, 0, 0);
                        let (ax, ay) = (
                            (ev::EV_ABS, ev::ABS_X, x as i32, raw.x as i32),
                            (ev::EV_ABS, ev::ABS_Y, y as i32, raw.y as i32),
                        );
                        if down {
                            self.publish(&[ax, ay, syn]);
                        } else {
                            // Where first, then the press: a tap lands where it was made.
                            self.publish(&[ax, ay, syn, (ev::EV_KEY, ev::BTN_LEFT, 1, 1), syn]);
                            down = true;
                        }
                    }
                    Ok(_) => misses += 1,
                    Err(e) => {
                        misses += 1;
                        if self.opts.log {
                            info!("spilcd: touch reading dropped: {:?}", e);
                        }
                    }
                }
                if !down && misses >= STUCK_MISSES {
                    self.wait_line_high();
                    break;
                }
                sched::sleep(TOUCH_PERIOD);
                released = if self.pressed() { 0 } else { released + 1 };
            }
            if down {
                let syn = (ev::EV_SYN, ev::SYN_REPORT, 0, 0);
                self.publish(&[(ev::EV_KEY, ev::BTN_LEFT, 0, 0), syn]);
            }
        }
    }
}
