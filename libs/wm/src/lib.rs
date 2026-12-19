//! # vibe-wm — the compositor engine and desktop shell of vibeOS
//!
//! Everything the compositor process does except talking to the kernel: the scene (windows,
//! stacking, focus, move/resize/maximize/minimize/fullscreen, snapping), server-side window
//! decorations, damage-tracked compositing, the client protocol state machine
//! ([`vibe_proto`]), keyboard layouts and auto-repeat, cursor images, and the built-in shell
//! (wallpaper, panel with taskbar / status / clock, app launcher, quick-settings & power menu,
//! the clock's calendar, Alt-Tab switcher).
//!
//! It is a pure library (`no_std` + `alloc`, no syscalls, no globals, no clock): the host —
//! the compositor's glue binary — feeds input, time and client messages, and drains pixels,
//! damage, client messages, cursor changes and host actions.
//!
//! ## Host contract
//!
//! **Setup.** Parse the fonts once (`vibe_ui::leak_font`), build a [`Config`] (screen size,
//! theme, layout, the launcher's [`AppEntry`] list) and call [`Engine::new`]. Map the
//! framebuffer and wrap it in a `vibe_gfx::Canvas` for every frame.
//!
//! **Inputs** (each takes `now`, a monotonic time in ms):
//! - pointer: [`Engine::pointer_motion`] (absolute screen pixels; scale the tablet's
//!   0..32767 range first), [`Engine::pointer_motion_relative`], [`Engine::pointer_button`]
//!   ([`vibe_proto::Button`]; [`button_from_evdev`] maps `BTN_*`), [`Engine::pointer_scroll`]
//!   (pixels; a wheel notch ≈ [`WHEEL_NOTCH`] px);
//! - keyboard: [`Engine::key`] with raw evdev codes (layout, modifiers, Caps Lock, dead
//!   keys and auto-repeat are done here);
//! - clients: [`Engine::client_connected`] → [`ClientId`], then per message either
//!   [`Engine::client_message`] (raw bytes + handles) or decode yourself and call
//!   [`Engine::client_request`]; [`Engine::client_disconnected`] when the channel closes;
//! - time: [`Engine::tick`] when [`Engine::next_deadline`] passes (a host that holds a due
//!   frame back waits for [`Engine::tick_deadline`] and its own instant instead; [`pacing`] is
//!   the arithmetic for displays that complete presents at a vertical sync);
//! - settings: [`Engine::set_status`], [`Engine::set_wall_clock`], [`Engine::set_dark`],
//!   [`Engine::set_layout`], [`Engine::set_reduce_motion`], [`Engine::set_apps`],
//!   [`Engine::resize_screen`], [`Engine::set_timezone`], [`Engine::set_clock_24h`],
//!   [`Engine::set_scale`].
//!
//! **Scale and resolution.** Everything the engine draws (frames, panel, launcher, menus,
//! switcher, cursors) is sized by the UI scale ([`Config::scale`], [`Engine::set_scale`]);
//! positions and sizes in the API stay physical pixels. A scale change keeps each window's
//! logical size and relative position (re-fitting maximized / tiled / fullscreen ones) and
//! tells clients through `Configure` + the settings event. A resolution requested through
//! [`vibe_proto::Setting::Resolution`] is not applied by the engine: it emits
//! [`HostAction::SetResolution`]; the host switches the display and reports the outcome with
//! [`Engine::resolution_changed`].
//!
//! **Desktop settings.** [`Engine::settings`] reports the current [`vibe_proto::Settings`];
//! clients read and change them through the protocol ([`vibe_proto::Request::GetSettings`],
//! [`vibe_proto::Request::SetSetting`]), the user through the shell (quick menu, layout chip).
//! The engine validates and applies every change at once (repaint + client notification) and,
//! for changes made by a client or the user (not the host's own `set_*` calls), emits
//! [`HostAction::SettingChanged`] so the host can persist it. [`prefs`] is the pure parser /
//! serializer of the preferences file and the defaults < file < command line resolution.
//!
//! **Client memory.** When a client attaches a buffer ([`vibe_proto::Request::AttachBuffer`],
//! one `Vmo` handle), the glue maps the `Vmo` read-only. On commit the engine copies the
//! damaged rows through the glue's [`ClientMemory`] into its own private copy, so a client
//! drawing during the copy cannot tear the screen and the client buffer is never read while
//! compositing. When the engine no longer needs a buffer it emits
//! [`HostAction::ReleaseBuffer`] (unmap + close the handle).
//!
//! **Outputs.**
//! - pixels: when [`Engine::frame_due`]`(now)`, call [`Engine::render`] with a canvas over
//!   the framebuffer; it returns the damaged [`vibe_gfx::Region`] to present (flush exactly
//!   those rectangles). Frames are paced to [`Config::frame_interval_ms`].
//! - client messages: [`Engine::next_event`] until `None` → encode with
//!   [`vibe_proto::Event::encode`] and write to the client's channel;
//! - host actions: [`Engine::next_action`] ([`HostAction`]: launch, power off, reboot,
//!   release a buffer, disconnect a misbehaving client);
//! - cursor: [`Engine::take_cursor`] (image changed: upload [`Engine::cursor_image`] with
//!   its hotspot, or hide) and [`Engine::pointer`] (move the hardware cursor). With
//!   [`Config::software_cursor`] the engine draws the cursor itself instead.
//!
//! **Idle.** With nothing animating, no key held and no commits, [`Engine::next_deadline`]
//! is only the clock's next minute (or `None` with [`Config::clock`] off), and `tick`/`render`
//! do no work and allocate nothing.
//!
//! ```ignore
//! // The glue loop (pseudo-Rust; `sys` is the vibeOS syscall layer).
//! let mut eng = Engine::new(config, fonts);
//! loop {
//!     let deadline = eng.next_deadline();               // None: sleep until an event
//!     let ready = sys::wait_many(&handles, deadline);   // input queue, listener, clients
//!     let now = sys::monotonic_ms();
//!     for ev in input_queue.drain() {
//!         match ev {
//!             Abs { x, y } => eng.pointer_motion(now, x * w / 32768, y * h / 32768),
//!             Key { code, down } if code >= 0x110 => {
//!                 if let Some(b) = button_from_evdev(code) { eng.pointer_button(now, b, down) }
//!             }
//!             Key { code, down } => eng.key(now, code, down),
//!             Wheel { notches } => eng.pointer_scroll(now, 0, -notches * WHEEL_NOTCH),
//!         }
//!     }
//!     if let Some(ch) = listener.accept() {
//!         match eng.client_connected() { Some(id) => clients.insert(id, ch), None => drop(ch) }
//!     }
//!     for (id, ch) in clients.readable() {
//!         while let Some((bytes, handles)) = ch.read() {              // bounded per loop
//!             match vibe_proto::Request::decode(&bytes, &handles) {
//!                 Ok(req) => {
//!                     if let Request::AttachBuffer { buffer, .. } = &req { maps.map(id, *buffer) }
//!                     eng.client_request(now, id, req, &maps);
//!                 }
//!                 Err(_) => eng.client_message(now, id, &bytes, &handles, &maps), // reports it
//!             }
//!         }
//!         if ch.closed() { eng.client_disconnected(now, id) }
//!     }
//!     eng.tick(now);
//!     if eng.frame_due(now) {
//!         let damage = eng.render(now, &mut fb_canvas);
//!         display.present(damage.rects());
//!     }
//!     while let Some((id, ev)) = eng.next_event() { ev.encode(&mut buf, &mut hs)?; clients[id].write(&buf) }
//!     while let Some(a) = eng.next_action() { /* Launch → spawn, PowerOff → psci, ReleaseBuffer → unmap+close, ... */ }
//!     if let Some(c) = eng.take_cursor() { gpu.set_cursor(c.map(|k| eng.cursor_image(k))) }
//!     gpu.move_cursor(eng.pointer());
//! }
//! ```
//!
//! ## Limits (per client, enforced; violations answer [`vibe_proto::Event::Error`], then
//! disconnect after [`MAX_ERRORS`])
//!
//! [`MAX_CLIENTS`] clients, [`MAX_WINDOWS_PER_CLIENT`] windows each ([`MAX_WINDOWS`] in
//! total), window and buffer sides ≤ [`MAX_WINDOW_DIM`], [`MAX_CLIENT_PIXELS`] pixels of
//! window copies per client (32 MiB), [`MAX_QUEUED_EVENTS`] undrained events per client.
//! Damage outside the buffer is clipped, commits without a buffer are rejected, a vanished
//! client's windows close with an animation drawn from the compositor's own copies.
//!
//! ## Shortcuts
//!
//! Alt+Tab / Alt+Shift+Tab: window switcher (release Alt to pick). Logo tapped alone or
//! Alt+F1: launcher (type to filter, arrows, Enter). Alt+F4: close. Alt+F10: maximize.
//! Alt+F11: fullscreen. Logo+Up: maximize, Logo+Down: restore / minimize, Logo+Left/Right:
//! tile to a half. Double-click a title bar: maximize. Drag a title bar to the top edge to
//! maximize, to the left/right edge to tile.
#![no_std]
#![warn(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod apps;
mod appicon;
mod calendar;
mod clients;
mod cursor;
mod dock;
mod engine;
mod frost;
mod genie;
mod input;
pub mod keymap;
mod look;
pub mod pacing;
mod popup;
pub mod prefs;
mod render;
mod shell;
mod wallpaper;
mod window;
mod wm;

use alloc::string::String;
use alloc::vec::Vec;

pub use cursor::{CursorImage, CursorKind, CursorSet};
pub use engine::{Engine, Stats, WindowInfo};
pub use keymap::{KeyEvent, Keyboard, Layout};
pub use vibe_gfx::{Point, Rect, Region, Size};
pub use vibe_ui::{Fonts, Icon};
pub use window::Mode;

/// Maximum simultaneously connected clients.
pub const MAX_CLIENTS: usize = 64;
/// Maximum windows per client.
pub const MAX_WINDOWS_PER_CLIENT: usize = 16;
/// Maximum windows overall.
pub const MAX_WINDOWS: usize = 256;
/// Largest window content / buffer side in pixels.
pub const MAX_WINDOW_DIM: i32 = 8192;
/// Pixels of compositor-side window copies a client may own (32 MiB).
pub const MAX_CLIENT_PIXELS: usize = 8 * 1024 * 1024;
/// Undrained events per client before it is disconnected.
pub const MAX_QUEUED_EVENTS: usize = 1024;
/// Protocol errors tolerated before a client is disconnected.
pub const MAX_ERRORS: u32 = 32;
/// Pixels per wheel notch (suggested scale for [`Engine::pointer_scroll`]).
pub const WHEEL_NOTCH: i32 = 48;

/// Identifies a connected client (assigned by [`Engine::client_connected`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(pub u32);

/// An application the launcher offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    /// Display name.
    pub name: String,
    /// Icon.
    pub icon: Icon,
    /// What the host runs ([`HostAction::Launch`]), e.g. a path in the initramfs.
    pub command: String,
    /// One window at a time (`apps.conf`'s `single`): starting it again brings the open one
    /// forward ([`Engine::app_launched`] tells which client a launch became).
    pub single: bool,
}

impl AppEntry {
    /// Convenience constructor.
    pub fn new(name: &str, icon: Icon, command: &str) -> AppEntry {
        AppEntry { name: String::from(name), icon, command: String::from(command), single: false }
    }

    /// The same entry, one window at a time.
    pub fn single(mut self) -> AppEntry {
        self.single = true;
        self
    }
}

/// System status shown in the panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// CPU load in percent (0..=100).
    pub cpu: u8,
    /// Memory in use (any unit, same as `mem_total`).
    pub mem_used: u64,
    /// Total memory.
    pub mem_total: u64,
    /// The supply (a Raspberry Pi's firmware flags): 0 fine, 1 under-voltage since boot,
    /// 2 under-voltage now (or the CPU throttled now). Shown as a lightning bolt.
    pub power: u8,
}

/// Engine configuration.
#[derive(Clone, Debug)]
pub struct Config {
    /// Screen size in pixels.
    pub screen: Size,
    /// Start in the dark theme.
    pub dark: bool,
    /// Keyboard layout.
    pub layout: Layout,
    /// No animations.
    pub reduce_motion: bool,
    /// Draw the cursor into the framebuffer (fallback when there is no hardware cursor).
    pub software_cursor: bool,
    /// Cursor image size in pixels at 100 % (32 = 1×); images are rasterized at this size
    /// times the UI scale, at most 64.
    pub cursor_size: i32,
    /// UI scale in percent (one of [`vibe_proto::SCALES`]; lowered to
    /// [`vibe_proto::clamp_scale`] if the screen is too small for it).
    pub scale: u16,
    /// The mode the display booted in (offered by the Settings app; default: `screen`).
    pub boot_screen: Option<Size>,
    /// The display cannot change mode (firmware framebuffer): only `screen` is offered.
    pub fixed_resolution: bool,
    /// The modes the display lists (empty: any of [`vibe_proto::MODES`]).
    pub modes: Vec<vibe_proto::Resolution>,
    /// Minimum time between frames (ms); 16 ≈ 60 Hz.
    pub frame_interval_ms: u32,
    /// Show the clock (wakes the engine once a minute).
    pub clock: bool,
    /// Time zone the host's wall clock is shifted by (minutes east of UTC; reported in
    /// [`Engine::settings`], see [`Engine::set_timezone`]).
    pub tz_minutes: i32,
    /// 24-hour panel clock (`false`: 12-hour with AM/PM).
    pub clock_24h: bool,
    /// Where sound goes ([`vibe_proto::Settings::sound_output`]; the engine only keeps and
    /// reports it).
    pub sound_output: u8,
    /// Sound volume in percent ([`vibe_proto::Settings::volume`]).
    pub volume: u8,
    /// Delay before key auto-repeat (ms).
    pub repeat_delay_ms: u16,
    /// Auto-repeat interval (ms).
    pub repeat_interval_ms: u16,
    /// Apps offered by the launcher.
    pub apps: Vec<AppEntry>,
    /// The board's identity (`vibe_brand::Identity`, the host decides it from the board's
    /// model): its wallpaper (RustPi, RustPi Banana) is the default one (shown when a picture
    /// cannot be read) and the launcher's footer names the board ("Banana Pi desktop").
    /// `None`: vibeOS (Lagoon).
    pub identity: Option<vibe_brand::Identity>,
    /// The wallpaper ([`vibe_proto::Settings::wallpaper`]; an invalid name means the default).
    pub wallpaper: alloc::string::String,
    /// The slideshow interval in minutes (0: never).
    pub wallpaper_minutes: u16,
    /// The window style ([`vibe_proto::Settings::window_style`]; an unknown one means Lagoon).
    pub window_style: u8,
    /// The Bay dock's pinned apps ([`vibe_proto::Settings::dock_pins`]).
    pub dock_pins: alloc::string::String,
    /// The accent colour ([`vibe_proto::Settings::accent`]; an unknown one means teal).
    pub accent: u8,
    /// Window animations on the display where it can ([`vibe_proto::Settings::gpu_anim`]).
    pub gpu_anim: bool,
    /// Several screens show the same picture ([`vibe_proto::Settings::mirror`]).
    pub mirror: bool,
    /// Where the other screens sit ([`vibe_proto::Settings::screen_side`]).
    pub screen_side: u8,
}

/// The network as the Bay top bar shows it ([`Engine::set_network`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetStatus {
    /// A network device exists.
    pub present: bool,
    /// The link is up and an address is configured.
    pub up: bool,
    /// The interface (the device carrying the network) is WiFi.
    pub wireless: bool,
    /// The IPv4 address, when configured.
    pub addr: Option<[u8; 4]>,
    /// A wired device: whether its cable has a link. `None`: no wired device.
    pub wired: Option<bool>,
    /// The WiFi radio. `None`: no WiFi hardware.
    pub wifi: Option<WifiState>,
}

/// The WiFi radio as the top bar's WiFi menu shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WifiState {
    /// Switched on.
    pub on: bool,
    /// Connected to `ssid`.
    pub connected: bool,
    /// Joining `ssid`.
    pub joining: bool,
    /// The network's name (lossy UTF-8).
    pub ssid: String,
    /// Signal, dBm (0: unknown).
    pub rssi: i32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            screen: Size::new(1280, 800),
            dark: false,
            layout: Layout::Us,
            reduce_motion: false,
            software_cursor: false,
            cursor_size: 32,
            scale: 100,
            boot_screen: None,
            fixed_resolution: false,
            modes: Vec::new(),
            frame_interval_ms: 16,
            clock: true,
            tz_minutes: 0,
            clock_24h: true,
            sound_output: vibe_proto::SOUND_AUTO,
            volume: 100,
            repeat_delay_ms: 500,
            repeat_interval_ms: 33,
            apps: Vec::new(),
            identity: None,
            wallpaper: alloc::string::String::from(vibe_proto::BUILTIN_WALLPAPERS[0]),
            wallpaper_minutes: 0,
            window_style: vibe_proto::WINDOW_LAGOON,
            dock_pins: alloc::string::String::from(vibe_proto::DEFAULT_DOCK_PINS),
            accent: 0,
            gpu_anim: true,
            mirror: false,
            screen_side: vibe_proto::SCREEN_RIGHT,
        }
    }
}

/// A part of an animating window's snapshot on the display ([`Engine::anim_planes`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnimPlane {
    /// The window ([`Engine::anim_snapshot`]).
    pub window: u32,
    /// Its snapshot's generation (a new one must be sent again).
    pub snap: u32,
    /// In the snapshot.
    pub src: Rect,
    /// On screen (inside it).
    pub dst: Rect,
    /// Opacity, 255 opaque.
    pub alpha: u8,
}

/// What the display's video plane should show ([`Engine::video_out`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoOut {
    /// The client.
    pub client: ClientId,
    /// The client's window id.
    pub window: u32,
    /// Which of the window's videos.
    pub slot: u8,
    /// The client's buffer number.
    pub index: u8,
    /// On screen (inside it).
    pub dst: Rect,
    /// The part of the picture (even coordinates).
    pub crop: Rect,
}

/// Something only the host can do, drained with [`Engine::next_action`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Start an app (the launcher's [`AppEntry::command`]).
    Launch {
        /// The command.
        command: String,
    },
    /// Start an app with extra arguments (the top bar's "Network Settings…": Settings at its
    /// Network page). The app is still the launcher's entry `command` (its capabilities, one
    /// window of a `single` app); `args` are fixed strings of the engine's, never a client's.
    LaunchWith {
        /// The entry's command.
        command: String,
        /// Appended to its arguments.
        args: Vec<String>,
    },
    /// Power the machine off.
    PowerOff,
    /// Reboot.
    Reboot,
    /// The engine no longer uses this buffer handle: unmap it and close the handle.
    ReleaseBuffer {
        /// Owner.
        client: ClientId,
        /// The handle from [`vibe_proto::Request::AttachBuffer`].
        buffer: u32,
    },
    /// The client misbehaved (too many errors, not draining its events): close its channel
    /// and then call [`Engine::client_disconnected`].
    Disconnect {
        /// The client.
        client: ClientId,
    },
    /// A client or the user changed a desktop setting (already applied and validated):
    /// persist it (see [`prefs`]). Not emitted for the host's own `set_*` calls.
    SettingChanged {
        /// The new value.
        setting: vibe_proto::Setting,
    },
    /// Load the wallpaper picture `path` (a PNG in [`vibe_proto::WALLPAPER_DIR`]) scaled to
    /// cover `size`, off the frame loop (it takes a while), then call
    /// [`Engine::wallpaper_loaded`] with it, or with `None` if it cannot be read.
    LoadWallpaper {
        /// The picture's path.
        path: alloc::string::String,
        /// The screen size it is for.
        size: Size,
    },
    /// The slideshow's time has come: choose the wallpaper after `current` (built-in ones
    /// first, then the pictures by name, round) and call [`Engine::rotate_wallpaper`].
    NextWallpaper {
        /// The wallpaper shown now.
        current: alloc::string::String,
    },
    /// The user switched the WiFi radio on or off (the top bar's WiFi menu): ask the kernel
    /// (`vibe_rt::wifi::set_power`); the network watch then reports the new state through
    /// [`Engine::set_network`].
    WifiPower {
        /// On (true) or off.
        on: bool,
    },
    /// The user asked for another screen mode (validated): switch the display to it, then
    /// call [`Engine::resolution_changed`] with the mode the display is in afterwards
    /// (unchanged if the switch failed).
    SetResolution {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// Settings asked: start or stop the remote desktop server as `/data/etc/rdpd.conf` says.
    ReloadRemoteDesktop,
}

/// Access to client buffer memory, implemented by the glue over its mappings.
pub trait ClientMemory {
    /// Copies `dst.len()` pixels starting at pixel `offset` (from the start of the mapping)
    /// of `client`'s buffer `buffer` into `dst`. Returns false if the buffer is unknown or
    /// the range is outside the mapping (the commit is then rejected). The engine only asks
    /// for ranges inside `stride × height` of the attached buffer, but the glue must still
    /// bounds-check against the real mapping. Reading shared memory that the client may be
    /// writing concurrently must be done with a raw/volatile copy in the glue.
    fn read(&self, client: ClientId, buffer: u32, offset: usize, dst: &mut [u32]) -> bool;
}

/// A [`ClientMemory`] with no buffers (every commit fails): for tests and for clients that
/// only use the protocol's non-pixel parts.
pub struct NoMemory;

impl ClientMemory for NoMemory {
    fn read(&self, _: ClientId, _: u32, _: usize, _: &mut [u32]) -> bool {
        false
    }
}

/// Maps an evdev button code (`BTN_LEFT` …) to a [`vibe_proto::Button`].
pub fn button_from_evdev(code: u16) -> Option<vibe_proto::Button> {
    use keymap::evdev::*;
    use vibe_proto::Button;
    Some(match code {
        BTN_LEFT => Button::Left,
        BTN_RIGHT => Button::Right,
        BTN_MIDDLE => Button::Middle,
        BTN_SIDE => Button::Back,
        BTN_EXTRA => Button::Forward,
        _ => return None,
    })
}
