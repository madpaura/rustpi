//! # vibe-proto — the client ⇄ compositor wire protocol of vibeOS
//!
//! Applications talk to the compositor over a kernel `Channel`: every message is a small byte
//! string plus up to [`MAX_HANDLES`] kernel handles travelling out-of-band. This crate defines
//! the typed messages of both directions and their compact binary encoding. It is pure
//! (`no_std` with `alloc`, no dependencies) and **total**: decoding arbitrary bytes yields a value or a
//! [`DecodeError`], never a panic.
//!
//! - [`Request`]: client → compositor (create a window, attach a buffer, commit damage, ...).
//! - [`Event`]: compositor → client (configure, pointer/key input, focus, frame done, ...).
//!
//! ## Session
//!
//! 1. The client connects and sends [`Request::Hello`] (protocol [`VERSION`], app name, icon).
//!    The compositor answers [`Event::Welcome`] (its version, screen size, light/dark theme).
//!    Any other request before `Hello` is a protocol error.
//! 2. The client picks a non-zero id for each window and sends [`Request::CreateWindow`]
//!    (title, kind, flags, initial / min / max **content** size — decorations are drawn by the
//!    compositor). The compositor answers [`Event::Configure`] with the size to use.
//! 3. The client allocates a shared-memory buffer (`Vmo`) of that size, draws into it and sends
//!    [`Request::AttachBuffer`] (the `Vmo` handle travels with the message) followed by
//!    [`Request::Commit`] listing the damaged rectangles. The window appears on its first
//!    commit. On commit the compositor copies the damaged pixels into its own copy, so the
//!    client may start drawing the next frame right away.
//! 4. After a commit, the client should wait for [`Event::FrameDone`] before committing again
//!    (one commit per displayed frame).
//! 5. On [`Event::Configure`] with a new size, the client allocates a new buffer, attaches it
//!    and commits it fully; until then the compositor keeps showing the old content.
//!
//! ## Encoding
//!
//! Byte 0 is the opcode (see the `OP_*`-numbered variants in the source); fields follow in
//! declaration order, little-endian, without padding:
//! `u8/u16/u32/i32/u64` as-is, `bool` as one byte `0`/`1` (anything else is an error), `char`
//! as `u32` (`0` = no character), strings as `u16` byte length + UTF-8 bytes, damage as `u8`
//! count + `count × (i32 x, i32 y, i32 w, i32 h)`. Messages must be consumed exactly (trailing
//! bytes are an error). Handles are not in the bytes: [`Request::AttachBuffer`] carries exactly
//! one handle, every other message none.
//!
//! ## Limits
//!
//! | what | limit |
//! |---|---|
//! | message bytes | [`MAX_BYTES`] (4096) |
//! | handles per message | [`MAX_HANDLES`] (4) |
//! | window title | [`MAX_TITLE`] bytes |
//! | app name | [`MAX_NAME`] bytes |
//! | damage rectangles per commit | [`MAX_DAMAGE_RECTS`] (more are merged into their bounds) |
//! | clipboard text | [`MAX_CLIPBOARD`] bytes |
//!
//! ## Mapping to `vibe_ui` (client-side glue)
//!
//! | compositor [`Event`] | `vibe_ui::Event` |
//! |---|---|
//! | `PointerEnter{x,y}` | `PointerEnter(Point(x,y))` |
//! | `PointerLeave` | `PointerLeave` |
//! | `PointerMotion{x,y}` | `PointerMove(Point(x,y))` |
//! | `PointerButton{pressed: true, ..}` | `PointerDown{pos, button, mods}` (`Back`/`Forward` ignored) |
//! | `PointerButton{pressed: false, ..}` | `PointerUp{pos, button}` |
//! | `Scroll{dx,dy}` | `Scroll{pos, dx, dy}` (pixels, positive = towards the end) |
//! | `Key{state: Pressed/Repeat}` | `KeyDown{key, mods}` then, if `text` is `Some(c)`, `Text(c)` |
//! | `Key{state: Released}` | `KeyUp{key, mods}` |
//! | `FocusIn` / `FocusOut` | `FocusGained` / `FocusLost` |
//! | `Configure{w,h}` | reallocate + attach a buffer, then `Resize(Size(w,h))` |
//! | `CloseRequested` | `CloseRequested` |
//! | `Clipboard{text}` | `Paste(text)` |
//! | `FrameDone` | (glue: allowed to paint + commit again) |
//!
//! [`Key`] maps 1:1 onto `vibe_ui::Key` for `Char`, `Enter` … `F(n)`; the modifier and media keys
//! (`Shift`, `Ctrl`, `Alt`, `AltGr`, `Logo`, `CapsLock`, `Menu`, ...) have no `vibe_ui`
//! equivalent and are dropped by the glue. [`Modifiers`] bits map to `vibe_ui::Modifiers`
//! (`ALTGR` and `CAPS_LOCK` are informational). Requests from `vibe_ui::Request`:
//! `SetTitle` → [`Request::SetTitle`], `SetCursor(shape)` → [`Request::SetCursor`] (same shape
//! names), `SetClipboard` → [`Request::SetClipboard`], `GetClipboard` →
//! [`Request::GetClipboard`], `Close` → [`Request::DestroyWindow`].
//!
//! ## Desktop settings
//!
//! [`Request::GetSettings`] answers [`Event::Settings`] with the current [`Settings`] (theme,
//! keyboard layout, time zone, reduce motion, 24-hour clock) and **subscribes** the client:
//! from then on every change, whoever made it (a client, the shell's quick menu, the panel),
//! is broadcast to it as another [`Event::Settings`]. [`Request::SetSetting`] changes one
//! [`Setting`]; the compositor validates it (an invalid value is answered with
//! [`ErrorCode::BadValue`]), applies it at once and persists it. Any greeted client may change
//! settings. [`Event::ThemeChanged`] is still sent to every client on a theme switch.
//!
//! ## Versioning
//!
//! [`VERSION`] changes only for incompatible changes (it must match exactly). Compatible
//! additions append messages with new opcodes, and a client only ever receives a new event
//! after opting in with a new request, so older clients are unaffected. A newer client talking
//! to an older compositor gets [`ErrorCode::Malformed`] for a request it does not know.
//! Additions since version 1 shipped: `GetSettings` (request 16), `SetSetting` (request 17),
//! `Settings` (event 16); then the display settings: `GetFullSettings` (request 18) answered
//! by `FullSettings` (event 17, every [`Settings`] field including the UI scale and the
//! screen resolution), and the [`Setting::Scale`] / [`Setting::Resolution`] values (tags 5 and
//! 6 of `SetSetting`). A client subscribed with `GetFullSettings` gets `FullSettings` (never
//! `Settings`) after every change; `Settings` keeps its version-1 encoding. `SetSize`
//! (request 19) lets a client resize its own window. Video: `VideoQuery` (request 20) answered
//! by `VideoSupport` (event 18; the display's formats, a `u32`, at its end: optional when
//! decoding, absent means I420), `VideoBuffer` (21, one handle; its last byte the picture
//! format: I420, the HEVC block's SAND or NV12), `VideoShow` (22; with a
//! slot: several videos per window), `VideoStop` (23). Remote desktop sound: `RemoteAudio`
//! (request 25) answered by `RemoteAudio` (event 19, one handle when the server runs), and
//! [`SOUND_REMOTE`] (sound output 4). Sound: [`Setting::SoundOutput`] / [`Setting::Volume`] (tags 7 and 8), carried at the
//! end of `FullSettings`. Wallpaper: [`Setting::Wallpaper`] / [`Setting::WallpaperMinutes`]
//! (tags 9 and 10), after them. Window style: [`Setting::WindowStyle`] (tag 11), after those;
//! the Bay dock's pinned apps: [`Setting::DockPins`] (tag 12), then the accent colour
//! ([`Setting::Accent`], tag 13), then the display-animation switch ([`Setting::GpuAnim`],
//! tag 14) and whether the display can ([`Settings::gpu_anim_available`]), then the screens:
//! mirrored or extended ([`Setting::Mirror`], tag 15), where the others sit
//! ([`Setting::ScreenSide`], tag 16) and how many there are ([`Settings::screens`]), last. The accent also rides on `Welcome` and `ThemeChanged`
//! (a byte after `dark`), so every client's toolkit follows it.
//!
//! ## Display: resolution and UI scale
//!
//! Everything on the wire is in physical pixels. The UI scale ([`Settings::scale`], one of
//! [`SCALES`]) tells clients how big to draw: a client lays out in logical units and
//! multiplies by `scale / 100` (vibe-app and vibe-ui do this). When the scale changes the
//! compositor resizes every window to keep its logical size (a `Configure` follows the
//! `FullSettings` event). The rule that keeps the desktop usable is [`scale_allowed`]: the
//! logical screen (`resolution × 100 / scale`) must be at least [`MIN_LOGICAL_W`] ×
//! [`MIN_LOGICAL_H`]. [`resolution_choices`] lists the modes the Settings app offers.
#![no_std]
#![warn(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::string::String;
use alloc::vec::Vec;

/// Protocol version spoken by this crate. The compositor accepts clients with the same major
/// version (this number); there is no negotiation beyond that.
pub const VERSION: u16 = 1;
/// Maximum size of one encoded message in bytes.
pub const MAX_BYTES: usize = 4096;
/// Maximum number of handles carried by one message.
pub const MAX_HANDLES: usize = 4;
/// Maximum length of a window title in bytes (longer titles are rejected by the encoder).
pub const MAX_TITLE: usize = 256;
/// Maximum length of an application name in bytes.
pub const MAX_NAME: usize = 64;
/// Maximum number of damage rectangles in one [`Request::Commit`].
pub const MAX_DAMAGE_RECTS: usize = 32;
/// Maximum clipboard text carried in one message, in bytes.
pub const MAX_CLIPBOARD: usize = 4000;
/// "No icon" value for [`Request::Hello`]'s `icon`.
pub const NO_ICON: u16 = 0xFFFF;
/// Maximum length of a keyboard layout name in [`Settings`] / [`Setting::Layout`], in bytes.
pub const MAX_LAYOUT_NAME: usize = 16;
/// Smallest time zone offset accepted by [`Setting::TzMinutes`] (UTC−12:00).
pub const TZ_MIN_MINUTES: i32 = -12 * 60;
/// Largest time zone offset accepted by [`Setting::TzMinutes`] (UTC+14:00).
pub const TZ_MAX_MINUTES: i32 = 14 * 60;
/// The UI scales (percent) accepted by [`Setting::Scale`].
pub const SCALES: [u16; 5] = [100, 125, 150, 175, 200];
/// Smallest logical screen width a scale may leave ([`scale_allowed`]).
pub const MIN_LOGICAL_W: u32 = 800;
/// Smallest logical screen height a scale may leave ([`scale_allowed`]).
pub const MIN_LOGICAL_H: u32 = 480;
/// The common display modes offered for [`Setting::Resolution`] (see [`resolution_choices`]).
pub const MODES: [Resolution; 11] = [
    Resolution::new(1024, 768),
    Resolution::new(1280, 720),
    Resolution::new(1280, 800),
    Resolution::new(1440, 900),
    Resolution::new(1680, 1050),
    Resolution::new(1920, 1080),
    Resolution::new(1920, 1200),
    Resolution::new(2560, 1440),
    Resolution::new(2560, 1600),
    Resolution::new(3440, 1440),
    Resolution::new(3840, 2160),
];
/// Largest mode area offered or accepted (3840 × 2160, "4K"; a framebuffer is 32 MiB there, and
/// the compositor keeps a wallpaper copy of the same size).
pub const MAX_MODE_PIXELS: u32 = 3840 * 2160;
/// Largest mode side accepted.
pub const MAX_MODE_SIDE: u16 = 4096;
/// Most modes a display may list ([`Settings::modes`]).
pub const MAX_DISPLAY_MODES: usize = 32;

/// True if `scale` (percent) is one of [`SCALES`] and leaves a logical screen of at least
/// [`MIN_LOGICAL_W`] × [`MIN_LOGICAL_H`] on a `res` screen. 100 % is always allowed.
pub fn scale_allowed(res: Resolution, scale: u16) -> bool {
    if !SCALES.contains(&scale) {
        return false;
    }
    scale == 100
        || (res.width as u32 * 100 >= MIN_LOGICAL_W * scale as u32
            && res.height as u32 * 100 >= MIN_LOGICAL_H * scale as u32)
}

/// The largest allowed scale at or below `scale` on a `res` screen (100 at worst).
pub fn clamp_scale(res: Resolution, scale: u16) -> u16 {
    SCALES
        .iter()
        .rev()
        .copied()
        .find(|&s| s <= scale && scale_allowed(res, s))
        .unwrap_or(100)
}

/// The modes the Settings app offers: [`MODES`] within [`MAX_MODE_PIXELS`], plus `current`
/// and `boot` (the mode the display started in), sorted by area then width, no duplicates.
pub fn resolution_choices(current: Resolution, boot: Resolution) -> Vec<Resolution> {
    let mut v: Vec<Resolution> = MODES
        .iter()
        .copied()
        .filter(|m| m.pixels() <= MAX_MODE_PIXELS)
        .collect();
    for m in [current, boot] {
        if m.width > 0 && m.height > 0 && !v.contains(&m) {
            v.push(m);
        }
    }
    v.sort_by_key(|m| (m.pixels(), m.width));
    v
}

/// The modes offered for a display that lists its own (`modes`, not empty): those, plus the
/// current and boot modes, smallest first. An empty list: [`resolution_choices`].
pub fn display_resolution_choices(current: Resolution, boot: Resolution, modes: &[Resolution]) -> Vec<Resolution> {
    if modes.is_empty() {
        return resolution_choices(current, boot);
    }
    let mut v: Vec<Resolution> = Vec::new();
    for &m in modes.iter().chain([current, boot].iter()) {
        if m.width > 0 && m.height > 0 && !v.contains(&m) {
            v.push(m);
        }
    }
    v.sort_by_key(|m| (m.pixels(), m.width));
    v
}

/// [`resolution_allowed`] for a display that lists its own modes (`modes`, not empty): one of
/// them or the current or boot mode, within the size limits. An empty list: the standard rule.
pub fn display_resolution_allowed(res: Resolution, current: Resolution, boot: Resolution, modes: &[Resolution]) -> bool {
    if modes.is_empty() {
        return resolution_allowed(res, current, boot);
    }
    res.width >= 320
        && res.height >= 240
        && res.width <= MAX_MODE_SIDE
        && res.height <= MAX_MODE_SIDE
        && (res == current || res == boot || modes.contains(&res))
}

/// True if `res` may be requested with [`Setting::Resolution`]: one of [`MODES`] or the
/// current or boot mode, and within the size limits.
pub fn resolution_allowed(res: Resolution, current: Resolution, boot: Resolution) -> bool {
    res.width >= 320
        && res.height >= 240
        && res.width <= MAX_MODE_SIDE
        && res.height <= MAX_MODE_SIDE
        && (res == current
            || res == boot
            || (MODES.contains(&res) && res.pixels() <= MAX_MODE_PIXELS))
}

// ---------------------------------------------------------------------------------------------
// Small value types

/// A rectangle in buffer (or content) pixel coordinates. Not validated by the codec: the
/// compositor clips it against the buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
}

impl Rect {
    /// Creates a rectangle.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    fn union(&self, o: &Rect) -> Rect {
        if self.w <= 0 || self.h <= 0 {
            return *o;
        }
        if o.w <= 0 || o.h <= 0 {
            return *self;
        }
        let x0 = self.x.min(o.x) as i64;
        let y0 = self.y.min(o.y) as i64;
        let x1 = (self.x as i64 + self.w as i64).max(o.x as i64 + o.w as i64);
        let y1 = (self.y as i64 + self.h as i64).max(o.y as i64 + o.h as i64);
        let c = |v: i64| v.clamp(0, i32::MAX as i64) as i32;
        Rect { x: x0 as i32, y: y0 as i32, w: c(x1 - x0), h: c(y1 - y0) }
    }
}

/// The damaged rectangles of a commit: a fixed-capacity list (no allocation). Pushing more
/// than [`MAX_DAMAGE_RECTS`] rectangles merges the extra ones into the last slot's bounds, so
/// the list always covers everything pushed.
#[derive(Clone, Copy, Debug)]
pub struct Damage {
    rects: [Rect; MAX_DAMAGE_RECTS],
    len: u8,
}

impl PartialEq for Damage {
    fn eq(&self, o: &Damage) -> bool {
        self.rects() == o.rects()
    }
}

impl Eq for Damage {}

impl Default for Damage {
    fn default() -> Self {
        Damage::new()
    }
}

impl Damage {
    /// An empty list.
    pub const fn new() -> Damage {
        Damage { rects: [Rect::new(0, 0, 0, 0); MAX_DAMAGE_RECTS], len: 0 }
    }

    /// A list holding one rectangle.
    pub fn from_rect(r: Rect) -> Damage {
        let mut d = Damage::new();
        d.push(r);
        d
    }

    /// Adds a rectangle (empty ones are ignored).
    pub fn push(&mut self, r: Rect) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        if (self.len as usize) < MAX_DAMAGE_RECTS {
            self.rects[self.len as usize] = r;
            self.len += 1;
        } else {
            let last = &mut self.rects[MAX_DAMAGE_RECTS - 1];
            *last = last.union(&r);
        }
    }

    /// The rectangles.
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len as usize]
    }

    /// True if no rectangle was pushed.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// What kind of window a client creates; decides decorations, stacking and placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WindowKind {
    /// An ordinary application window.
    #[default]
    Normal,
    /// A dialog: placed centered over its parent, stacked above it, no minimize button.
    Dialog,
    /// A small tool window (palette, inspector): kept above normal windows, no taskbar entry.
    Utility,
}

/// Window creation flags (bit set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowFlags(pub u32);

impl WindowFlags {
    /// No flag.
    pub const NONE: WindowFlags = WindowFlags(0);
    /// The user may resize and maximize the window.
    pub const RESIZABLE: WindowFlags = WindowFlags(1);
    /// Place the window centered instead of cascading.
    pub const CENTERED: WindowFlags = WindowFlags(2);
    /// Do not show the window in the taskbar / window switcher.
    pub const SKIP_TASKBAR: WindowFlags = WindowFlags(4);
    /// Bits the compositor understands; others are ignored.
    pub const ALL: u32 = 7;

    /// True if every bit of `f` is set.
    pub const fn has(self, f: WindowFlags) -> bool {
        self.0 & f.0 == f.0
    }
    /// Union of two flag sets.
    pub const fn with(self, f: WindowFlags) -> WindowFlags {
        WindowFlags(self.0 | f.0)
    }
}

/// Window state bits reported in [`Event::Configure`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowStates(pub u8);

impl WindowStates {
    /// The window has keyboard focus.
    pub const FOCUSED: u8 = 1;
    /// Maximized (fills the work area).
    pub const MAXIMIZED: u8 = 2;
    /// Fullscreen (fills the screen, no decorations).
    pub const FULLSCREEN: u8 = 4;
    /// Minimized (hidden in the taskbar).
    pub const MINIMIZED: u8 = 8;
    /// Being resized interactively (sizes change every frame).
    pub const RESIZING: u8 = 16;
    /// Tiled to one half of the screen.
    pub const TILED: u8 = 32;

    /// True if `bit` is set.
    pub const fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// Window edges for interactive resizing (bit set; corners combine two bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Edges(pub u8);

impl Edges {
    /// Left edge.
    pub const LEFT: u8 = 1;
    /// Right edge.
    pub const RIGHT: u8 = 2;
    /// Top edge.
    pub const TOP: u8 = 4;
    /// Bottom edge.
    pub const BOTTOM: u8 = 8;
}

/// Mouse cursor shapes a client can ask for (a superset of `vibe_ui::CursorShape`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    /// The normal arrow.
    #[default]
    Default,
    /// Pointing hand (links, clickable items).
    Pointer,
    /// Text I-beam.
    Text,
    /// Horizontal (east-west) resize.
    ResizeH,
    /// Vertical (north-south) resize.
    ResizeV,
    /// Crosshair.
    Crosshair,
    /// Action not allowed.
    NotAllowed,
    /// Busy / working.
    Busy,
    /// No cursor.
    Hidden,
    /// Diagonal resize, top-left ⇄ bottom-right.
    ResizeNwse,
    /// Diagonal resize, top-right ⇄ bottom-left.
    ResizeNesw,
    /// Move (four arrows).
    Move,
}

impl CursorShape {
    const ALL: [CursorShape; 12] = [
        CursorShape::Default,
        CursorShape::Pointer,
        CursorShape::Text,
        CursorShape::ResizeH,
        CursorShape::ResizeV,
        CursorShape::Crosshair,
        CursorShape::NotAllowed,
        CursorShape::Busy,
        CursorShape::Hidden,
        CursorShape::ResizeNwse,
        CursorShape::ResizeNesw,
        CursorShape::Move,
    ];
    fn code(self) -> u8 {
        CursorShape::ALL.iter().position(|&s| s == self).unwrap_or(0) as u8
    }
    fn from_code(c: u8) -> Option<CursorShape> {
        CursorShape::ALL.get(c as usize).copied()
    }
}

/// Modifier keys held during an input event (bit set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(pub u8);

impl Modifiers {
    /// No modifier.
    pub const NONE: Modifiers = Modifiers(0);
    /// Shift.
    pub const SHIFT: u8 = 1;
    /// Control (the shortcut modifier).
    pub const CTRL: u8 = 2;
    /// Alt (left Alt; right Alt too on layouts without AltGr).
    pub const ALT: u8 = 4;
    /// Logo / super.
    pub const LOGO: u8 = 8;
    /// AltGr (right Alt on layouts that use it for a third level).
    pub const ALTGR: u8 = 16;
    /// Caps Lock is on (a lock state, not a held key).
    pub const CAPS_LOCK: u8 = 32;

    /// True if `bit` is set.
    pub const fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    /// Primary.
    Left,
    /// Secondary.
    Right,
    /// Middle / wheel.
    Middle,
    /// Side button "back".
    Back,
    /// Side button "forward".
    Forward,
}

impl Button {
    const ALL: [Button; 5] = [Button::Left, Button::Right, Button::Middle, Button::Back, Button::Forward];
}

/// A logical key: the keyboard layout is applied by the compositor.
///
/// Printable keys are `Char` with the **unshifted** character of the key on the active layout
/// (lower-case letters; e.g. `Char('a')` for the key labelled A on both QWERTY and AZERTY) —
/// meant for shortcuts. The text a key produces (with Shift, AltGr, Caps Lock and dead keys
/// applied) travels separately in [`Event::Key`]'s `text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A printable key (unshifted character).
    Char(char),
    /// Return / keypad Enter.
    Enter,
    /// Escape.
    Escape,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Tab.
    Tab,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Insert.
    Insert,
    /// Function key 1..=24.
    F(u8),
    /// Either Shift.
    Shift,
    /// Either Control.
    Ctrl,
    /// Alt.
    Alt,
    /// AltGr.
    AltGr,
    /// Either logo key.
    Logo,
    /// Caps Lock.
    CapsLock,
    /// The context-menu key.
    Menu,
    /// Print Screen / SysRq.
    PrintScreen,
    /// Pause.
    Pause,
    /// Volume up.
    VolumeUp,
    /// Volume down.
    VolumeDown,
    /// Mute.
    Mute,
    /// A key without logical meaning; the raw evdev code.
    Unknown(u16),
}

/// Whether a key went down, auto-repeated or went up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyState {
    /// Released.
    Released,
    /// Pressed.
    Pressed,
    /// Auto-repeat while held (generated by the compositor).
    Repeat,
}

/// Why the compositor rejected a request (sent in [`Event::Error`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// The message did not decode.
    Malformed,
    /// A request arrived before `Hello`, or `Hello` was sent twice.
    Handshake,
    /// Unsupported protocol version.
    Version,
    /// Unknown window id, or the id is already in use.
    BadWindow,
    /// A size, stride or value is out of range.
    BadValue,
    /// A per-client limit (windows, memory, queue) was hit.
    Limit,
    /// Commit without an attached buffer, or the buffer could not be read.
    NoBuffer,
}

impl ErrorCode {
    const ALL: [ErrorCode; 7] = [
        ErrorCode::Malformed,
        ErrorCode::Handshake,
        ErrorCode::Version,
        ErrorCode::BadWindow,
        ErrorCode::BadValue,
        ErrorCode::Limit,
        ErrorCode::NoBuffer,
    ];
}

/// A screen mode in pixels (`0 × 0`: unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Resolution {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

impl Resolution {
    /// `width × height`.
    pub const fn new(width: u16, height: u16) -> Resolution {
        Resolution { width, height }
    }

    /// Number of pixels.
    pub const fn pixels(self) -> u32 {
        self.width as u32 * self.height as u32
    }

    /// Parses `"1920x1200"` (also `X` or `×`).
    pub fn parse(s: &str) -> Option<Resolution> {
        let s = s.trim();
        let (w, h) = s.split_once(['x', 'X']).or_else(|| s.split_once('×'))?;
        let num = |t: &str| -> Option<u16> {
            let t = t.trim();
            if t.is_empty() || t.len() > 5 || !t.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            t.parse().ok()
        };
        let (w, h) = (num(w)?, num(h)?);
        (w > 0 && h > 0).then_some(Resolution::new(w, h))
    }
}

impl core::fmt::Display for Resolution {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// The desktop preferences, as reported by [`Event::Settings`] (the version-1 fields) and
/// [`Event::FullSettings`] (all of them).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Settings {
    /// Dark theme.
    pub dark: bool,
    /// Keyboard layout: short lower-case name (`"us"`, `"fr"`), ≤ [`MAX_LAYOUT_NAME`] bytes.
    pub layout: String,
    /// Local time = UTC + this many minutes.
    pub tz_minutes: i32,
    /// Animations off.
    pub reduce_motion: bool,
    /// The panel clock shows 24-hour time (`false`: 12-hour with AM/PM).
    pub clock_24h: bool,
    /// UI scale in percent (one of [`SCALES`]).
    pub scale: u16,
    /// The current screen mode (`0 × 0` in a preferences file: keep the boot mode).
    pub resolution: Resolution,
    /// The mode the display started in (always offered by [`resolution_choices`]).
    pub boot_resolution: Resolution,
    /// The display cannot change mode (a firmware framebuffer): only the current resolution
    /// is offered, and [`Setting::Resolution`] accepts nothing else.
    pub fixed_resolution: bool,
    /// The modes the display lists (a monitor behind firmware: what it and the link support),
    /// at most [`MAX_DISPLAY_MODES`]; empty: any of [`MODES`].
    pub modes: Vec<Resolution>,
    /// Where sound goes: one of [`SOUND_AUTO`], [`SOUND_HEADPHONES`], [`SOUND_HDMI`],
    /// [`SOUND_BLUETOOTH`], [`SOUND_REMOTE`].
    pub sound_output: u8,
    /// Sound volume in percent, `0..=100` (0: silent).
    pub volume: u8,
    /// The wallpaper: a built-in one ([`BUILTIN_WALLPAPERS`]) or a picture in
    /// [`WALLPAPER_DIR`] (see [`wallpaper_ok`]).
    pub wallpaper: String,
    /// Change the wallpaper every this many minutes (0: never), up to
    /// [`MAX_WALLPAPER_MINUTES`].
    pub wallpaper_minutes: u16,
    /// How the compositor draws window frames: [`WINDOW_LAGOON`] or [`WINDOW_BAY`].
    pub window_style: u8,
    /// The apps kept in the Bay dock, by launcher name, comma-separated (see [`dock_pins_ok`]).
    pub dock_pins: String,
    /// The accent colour of buttons, toggles, selections and focus: an index into [`ACCENTS`].
    pub accent: u8,
    /// Window animations on the display's hardware (scaled by it, no CPU drawing per frame)
    /// where it can: the user's choice.
    pub gpu_anim: bool,
    /// The display can animate windows itself (reported by the compositor; not a preference).
    pub gpu_anim_available: bool,
    /// With several screens: all show the primary one's picture (else the desktop extends over
    /// them).
    pub mirror: bool,
    /// Where the other screens sit, extended: [`SCREEN_RIGHT`], [`SCREEN_LEFT`],
    /// [`SCREEN_ABOVE`] or [`SCREEN_BELOW`] of the primary one, in order.
    pub screen_side: u8,
    /// How many screens are connected (reported by the compositor; not a preference).
    pub screens: u8,
}

/// [`Settings::screen_side`]: the other screens to the primary one's right.
pub const SCREEN_RIGHT: u8 = 0;
/// … to its left.
pub const SCREEN_LEFT: u8 = 1;
/// … above it.
pub const SCREEN_ABOVE: u8 = 2;
/// … below it.
pub const SCREEN_BELOW: u8 = 3;

/// Longest [`Settings::dock_pins`] text.
pub const MAX_DOCK_PINS: usize = 1024;
/// The Bay dock's apps until the user changes them (names missing from the launcher are
/// skipped).
pub const DEFAULT_DOCK_PINS: &str = "Files,Terminal,Editor,Calculator,System Monitor,Settings";

/// A valid [`Settings::dock_pins`]: at most [`MAX_DOCK_PINS`] bytes, no control characters
/// (names are the launcher's; empty: nothing pinned).
pub fn dock_pins_ok(s: &str) -> bool {
    s.len() <= MAX_DOCK_PINS && !s.chars().any(char::is_control)
}

/// [`Settings::window_style`]: the Lagoon frames (app badge, title on the left, controls on
/// the right).
pub const WINDOW_LAGOON: u8 = 0;
/// [`Settings::window_style`]: Bay frames (round coloured controls on the left, centred title,
/// larger corners, neutral greys).
pub const WINDOW_BAY: u8 = 1;
/// The window styles by id, indexed by [`Settings::window_style`] (the default first).
pub const WINDOW_STYLES: [&str; 2] = ["lagoon", "bay"];

/// The accent colours by id, indexed by [`Settings::accent`] (the default, vibeOS teal, first;
/// the colours themselves are `vibe_ui::ACCENTS`, in the same order).
pub const ACCENTS: [&str; 9] = ["teal", "blue", "purple", "pink", "red", "orange", "yellow", "green", "graphite"];

/// The built-in wallpapers by id (drawn by `vibe_brand::wallpapers`), the default first:
/// Lagoon, RustPi (the Raspberry Pi's), Ember, RustPi Banana (the Banana Pi's).
pub const BUILTIN_WALLPAPERS: [&str; 4] = ["lagoon", "rustpi", "ember", "banana"];
/// Where wallpaper pictures live (PNG files); [`Setting::Wallpaper`] names one by its path.
pub const WALLPAPER_DIR: &str = "/data/wallpapers";
/// Longest wallpaper name (a picture's path).
pub const MAX_WALLPAPER_NAME: usize = 255;
/// Longest slideshow interval accepted (a day).
pub const MAX_WALLPAPER_MINUTES: u16 = 24 * 60;
/// The slideshow intervals the Settings app offers (0: never).
pub const WALLPAPER_MINUTES: [u16; 6] = [0, 1, 5, 15, 30, 60];

/// A wallpaper picture's file name if `name` is the path of one: `WALLPAPER_DIR/NAME.png`,
/// `.jpg` or `.jpeg` (any case; JPEG pictures need the Raspberry Pi's hardware decoder), one
/// path component, no control characters, at most [`MAX_WALLPAPER_NAME`] bytes in all.
pub fn wallpaper_picture(name: &str) -> Option<&str> {
    let file = name.strip_prefix(WALLPAPER_DIR)?.strip_prefix('/')?;
    let ends = |ext: &str| {
        file.len() > ext.len()
            && file.is_char_boundary(file.len() - ext.len())
            && file[file.len() - ext.len()..].eq_ignore_ascii_case(ext)
    };
    let ok = name.len() <= MAX_WALLPAPER_NAME
        && !file.contains('/')
        && !file.starts_with('.')
        && (ends(".png") || ends(".jpg") || ends(".jpeg"))
        && !file.chars().any(char::is_control);
    ok.then_some(file)
}

/// A valid [`Settings::wallpaper`]: a built-in id or a picture's path.
pub fn wallpaper_ok(name: &str) -> bool {
    BUILTIN_WALLPAPERS.contains(&name) || wallpaper_picture(name).is_some()
}

/// [`Settings::sound_output`]: the firmware chooses (HDMI when the monitor takes sound).
pub const SOUND_AUTO: u8 = 0;
/// [`Settings::sound_output`]: the headphone jack.
pub const SOUND_HEADPHONES: u8 = 1;
/// [`Settings::sound_output`]: HDMI.
pub const SOUND_HDMI: u8 = 2;
/// [`Settings::sound_output`]: the connected Bluetooth headset or speaker (else automatic).
pub const SOUND_BLUETOOTH: u8 = 3;
/// [`Settings::sound_output`]: the remote desktop client's speakers, while one with sound
/// is logged in (else automatic). Apps reach it through [`Request::RemoteAudio`].
pub const SOUND_REMOTE: u8 = 4;
/// The highest [`Settings::sound_output`] value.
pub const SOUND_LAST: u8 = SOUND_REMOTE;

impl Default for Settings {
    /// The built-in defaults: light, US layout, UTC, animations on, 24-hour clock, 100 %,
    /// resolution unknown.
    fn default() -> Self {
        Settings {
            dark: false,
            layout: String::from("us"),
            tz_minutes: 0,
            reduce_motion: false,
            clock_24h: true,
            scale: 100,
            resolution: Resolution::default(),
            boot_resolution: Resolution::default(),
            fixed_resolution: false,
            modes: Vec::new(),
            sound_output: SOUND_AUTO,
            volume: 100,
            wallpaper: String::from(BUILTIN_WALLPAPERS[0]),
            wallpaper_minutes: 0,
            window_style: WINDOW_LAGOON,
            dock_pins: String::from(DEFAULT_DOCK_PINS),
            accent: 0,
            gpu_anim: true,
            gpu_anim_available: false,
            mirror: false,
            screen_side: SCREEN_RIGHT,
            screens: 1,
        }
    }
}

impl Settings {
    /// Applies one change (no validation: the compositor validates).
    pub fn apply(&mut self, s: &Setting) {
        match s {
            Setting::Dark(v) => self.dark = *v,
            Setting::Layout(v) => self.layout = v.clone(),
            Setting::TzMinutes(v) => self.tz_minutes = *v,
            Setting::ReduceMotion(v) => self.reduce_motion = *v,
            Setting::Clock24h(v) => self.clock_24h = *v,
            Setting::Scale(v) => self.scale = *v,
            Setting::Resolution { w, h } => self.resolution = Resolution::new(*w, *h),
            Setting::SoundOutput(v) => self.sound_output = *v,
            Setting::Volume(v) => self.volume = *v,
            Setting::Wallpaper(v) => self.wallpaper = v.clone(),
            Setting::WallpaperMinutes(v) => self.wallpaper_minutes = *v,
            Setting::WindowStyle(v) => self.window_style = *v,
            Setting::DockPins(v) => self.dock_pins = v.clone(),
            Setting::Accent(v) => self.accent = *v,
            Setting::GpuAnim(v) => self.gpu_anim = *v,
            Setting::Mirror(v) => self.mirror = *v,
            Setting::ScreenSide(v) => self.screen_side = *v,
        }
    }

    /// The resolution choices for these settings ([`resolution_choices`]).
    pub fn resolution_choices(&self) -> Vec<Resolution> {
        if self.fixed_resolution {
            return alloc::vec![self.resolution];
        }
        display_resolution_choices(self.resolution, self.boot_resolution, &self.modes)
    }
}

/// One desktop setting and its new value ([`Request::SetSetting`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Setting {
    /// Dark (`true`) or light theme.
    Dark(bool),
    /// Keyboard layout by short name (`"us"`, `"fr"`; unknown names are rejected).
    Layout(String),
    /// Time zone, minutes east of UTC, in [`TZ_MIN_MINUTES`]`..=`[`TZ_MAX_MINUTES`].
    TzMinutes(i32),
    /// Animations off (`true`) or on.
    ReduceMotion(bool),
    /// 24-hour (`true`) or 12-hour clock.
    Clock24h(bool),
    /// UI scale in percent: one of [`SCALES`] allowed on the current screen
    /// ([`scale_allowed`]); others are rejected.
    Scale(u16),
    /// Screen mode in pixels, one allowed by [`resolution_allowed`]. If the current scale
    /// is not allowed on the new mode it is lowered to [`clamp_scale`]. If the mode switch
    /// fails the desktop stays in its old mode and reports it in the next settings event.
    Resolution {
        /// Width.
        w: u16,
        /// Height.
        h: u16,
    },
    /// Where sound goes: [`SOUND_AUTO`], [`SOUND_HEADPHONES`], [`SOUND_HDMI`],
    /// [`SOUND_BLUETOOTH`] or [`SOUND_REMOTE`] (others are rejected).
    SoundOutput(u8),
    /// Sound volume in percent, `0..=100` (more is rejected).
    Volume(u8),
    /// The wallpaper (names failing [`wallpaper_ok`] are rejected). A picture that cannot be
    /// read leaves the built-in default on the screen, reported in the next settings event.
    Wallpaper(String),
    /// The slideshow interval in minutes, `0..=`[`MAX_WALLPAPER_MINUTES`] (0: never; more is
    /// rejected): the desktop then moves to the next wallpaper (built-in ones, then the
    /// pictures in [`WALLPAPER_DIR`] by name) every so often, without saving it.
    WallpaperMinutes(u16),
    /// The window style: [`WINDOW_LAGOON`] or [`WINDOW_BAY`] (others are rejected).
    WindowStyle(u8),
    /// The Bay dock's pinned apps ([`Settings::dock_pins`]; invalid text is rejected).
    DockPins(String),
    /// The accent colour: an index into [`ACCENTS`] (others are rejected).
    Accent(u8),
    /// Window animations on the display's hardware where it can ([`Settings::gpu_anim`]).
    GpuAnim(bool),
    /// Several screens show the same picture ([`Settings::mirror`]).
    Mirror(bool),
    /// Where the other screens sit ([`Settings::screen_side`]; others are rejected).
    ScreenSide(u8),
}

// ---------------------------------------------------------------------------------------------
// Messages

/// Client → compositor messages.
// `Commit` carries its damage inline (≈ 0.5 KiB) so the per-frame hot path never allocates.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// First message of a session: protocol version and app identity (shown in the taskbar).
    /// `icon` is an index into `vibe_ui::Icon::ALL`, or [`NO_ICON`].
    Hello {
        /// Must equal [`VERSION`].
        version: u16,
        /// Application name (≤ [`MAX_NAME`] bytes).
        app_name: String,
        /// Icon index or [`NO_ICON`].
        icon: u16,
    },
    /// Creates a window with a client-chosen non-zero id. Sizes are **content** sizes in
    /// pixels; `max_* == 0` means unlimited. The compositor answers with [`Event::Configure`].
    CreateWindow {
        /// Client-chosen id (non-zero, unique among the client's live windows).
        window: u32,
        /// Kind of window.
        kind: WindowKind,
        /// Parent window id for dialogs (0 = none).
        parent: u32,
        /// Flags.
        flags: WindowFlags,
        /// Initial title (≤ [`MAX_TITLE`] bytes).
        title: String,
        /// Wanted content width.
        width: u32,
        /// Wanted content height.
        height: u32,
        /// Minimum content width.
        min_width: u32,
        /// Minimum content height.
        min_height: u32,
        /// Maximum content width (0 = unlimited).
        max_width: u32,
        /// Maximum content height (0 = unlimited).
        max_height: u32,
    },
    /// Destroys a window (the compositor plays the close animation from its own copy).
    DestroyWindow {
        /// Window id.
        window: u32,
    },
    /// Attaches a shared-memory buffer (`Vmo`, one handle) of `width × height` pixels with rows
    /// `stride` pixels apart (format: premultiplied `0xAARRGGBB`). Replaces the previous
    /// buffer; the next commit must cover the whole buffer (it is copied fully anyway).
    AttachBuffer {
        /// Window id.
        window: u32,
        /// The `Vmo` handle (travels out-of-band).
        buffer: u32,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Row pitch in pixels (≥ width).
        stride: u32,
    },
    /// The listed rectangles of the attached buffer changed: the compositor copies them now
    /// and shows them on the next frame, then sends [`Event::FrameDone`].
    Commit {
        /// Window id.
        window: u32,
        /// Damaged rectangles in buffer coordinates.
        damage: Damage,
    },
    /// Changes the title.
    SetTitle {
        /// Window id.
        window: u32,
        /// New title.
        title: String,
    },
    /// Changes the content size limits (`max == 0` = unlimited).
    SetSizeLimits {
        /// Window id.
        window: u32,
        /// Minimum width.
        min_width: u32,
        /// Minimum height.
        min_height: u32,
        /// Maximum width.
        max_width: u32,
        /// Maximum height.
        max_height: u32,
    },
    /// The cursor shape to show while the pointer is over the window's content.
    SetCursor {
        /// Window id.
        window: u32,
        /// Shape.
        shape: CursorShape,
    },
    /// Minimizes the window to the taskbar.
    Minimize {
        /// Window id.
        window: u32,
    },
    /// Maximizes (`on`) or restores the window.
    SetMaximized {
        /// Window id.
        window: u32,
        /// Maximized?
        on: bool,
    },
    /// Enters (`on`) or leaves fullscreen.
    SetFullscreen {
        /// Window id.
        window: u32,
        /// Fullscreen?
        on: bool,
    },
    /// Starts an interactive move driven by the pointer button currently held over the
    /// window (for client-drawn drag areas). Ignored if no button is held over it.
    StartMove {
        /// Window id.
        window: u32,
    },
    /// Starts an interactive resize from `edges` (same conditions as `StartMove`).
    StartResize {
        /// Window id.
        window: u32,
        /// Edges being dragged.
        edges: Edges,
    },
    /// Puts text on the clipboard (≤ [`MAX_CLIPBOARD`] bytes).
    SetClipboard {
        /// Text.
        text: String,
    },
    /// Asks for the clipboard; answered by [`Event::Clipboard`].
    GetClipboard,
    /// Asks for the desktop settings: answered by [`Event::Settings`], and every later change
    /// is broadcast to this client as another [`Event::Settings`].
    GetSettings,
    /// Changes one desktop setting (validated, applied at once, persisted).
    SetSetting {
        /// The setting and its new value.
        setting: Setting,
    },
    /// Like [`Request::GetSettings`] for every field (UI scale, resolution, ...): answered by
    /// [`Event::FullSettings`], and every later change is sent as another `FullSettings`.
    GetFullSettings,
    /// Asks for a new content size (pixels; clamped to the window's limits and the screen),
    /// e.g. a terminal keeping its grid across a UI scale change. Only windows in the normal
    /// (not maximized, tiled or fullscreen) state are resized; a `Configure` answers.
    SetSize {
        /// Window id.
        window: u32,
        /// Content width.
        width: u32,
        /// Content height.
        height: u32,
    },
    /// Asks whether the display has a video plane (hardware scaling and colour conversion of
    /// YUV pictures under the desktop) and which formats it takes: answered by
    /// [`Event::VideoSupport`].
    VideoQuery,
    /// Registers a picture buffer for a window's video (one handle: a VMO of the kind the
    /// display takes, a `VC_BUFFER` on the Raspberry Pi, a physically contiguous one on the
    /// Amlogic boards) as number `index` (replacing a buffer of that number): a picture of
    /// `width × height` in `format` ([`VIDEO_I420`], [`VIDEO_NV12`]: planes at `offsets`, rows
    /// `pitches` bytes apart; [`VIDEO_SAND8`], [`VIDEO_SAND10`]: the HEVC block's columns, as
    /// `vibe_abi::display::VIDEO_SAND8`). A format the display does not take is refused with
    /// [`ErrorCode::BadValue`].
    VideoBuffer {
        /// Window id.
        window: u32,
        /// Buffer number (below [`MAX_VIDEO_BUFFERS`]).
        index: u8,
        /// The `Vmo` handle (travels out-of-band).
        buffer: u32,
        /// Picture width.
        width: u32,
        /// Picture height.
        height: u32,
        /// Byte offsets of the planes: Y, U, V ([`VIDEO_I420`]) or Y, CbCr and 0
        /// ([`VIDEO_NV12`]).
        offsets: [u32; 3],
        /// Row pitches of the planes, as `offsets`.
        pitches: [u32; 3],
        /// BT.709 colours (else BT.601).
        bt709: bool,
        /// [`VIDEO_I420`], [`VIDEO_SAND8`], [`VIDEO_SAND10`] or [`VIDEO_NV12`] (this
        /// protocol's numbers, not the kernel's `display::VIDEO_*`).
        format: u8,
    },
    /// Shows buffer `index` scaled into `area` (content coordinates) as the window's video
    /// number `slot` (a window shows up to [`MAX_VIDEO_SLOTS`] at once, each on its own
    /// display plane: a camera wall; a player uses slot 0): `crop` is the part of the picture
    /// shown. The compositor makes that area of the window transparent while the window is
    /// shown whole and still; the client draws nothing there that matters. An `area` that is
    /// empty once clipped to the content hides that slot's video and keeps the buffers
    /// (`VideoStop` forgets them all).
    VideoShow {
        /// Window id.
        window: u32,
        /// Which of the window's videos (below [`MAX_VIDEO_SLOTS`]).
        slot: u8,
        /// Buffer number.
        index: u8,
        /// Where in the window's content.
        area: Rect,
        /// The part of the picture.
        crop: Rect,
    },
    /// Stops showing video in the window and forgets its buffers.
    VideoStop {
        /// Window id.
        window: u32,
    },
    /// The remote desktop settings (`/data/etc/rdpd.conf`) changed: the compositor starts or
    /// stops the remote desktop server as they now say (Settings -> Remote Login).
    ReloadRemoteDesktop,
    /// Asks for a channel to the remote desktop server's sound (`vibe_rt::remoteaudio`):
    /// answered by [`Event::RemoteAudio`].
    RemoteAudio,
}

/// [`Request::VideoBuffer`] format: I420 (three planes).
pub const VIDEO_I420: u8 = 0;
/// [`Request::VideoBuffer`] format: the HEVC block's 8-bit SAND columns.
pub const VIDEO_SAND8: u8 = 1;
/// [`Request::VideoBuffer`] format: the HEVC block's 10-bit SAND columns.
pub const VIDEO_SAND10: u8 = 2;
/// [`Request::VideoBuffer`] format: NV12 (Y, then one plane of interleaved Cb, Cr pairs at
/// half resolution both ways; the third `offsets`/`pitches` entry zero): what the Amlogic
/// boards' decoder writes.
pub const VIDEO_NV12: u8 = 3;
/// The bit of `format` in [`Event::VideoSupport`]'s `formats`.
pub const fn video_format_bit(format: u8) -> u32 {
    if format < 16 { 1 << format } else { 0 }
}

/// Buffers a window's videos may register ([`Request::VideoBuffer`]), all slots together.
pub const MAX_VIDEO_BUFFERS: u8 = 96;
/// Videos a window shows at once ([`Request::VideoShow`]).
pub const MAX_VIDEO_SLOTS: u8 = 9;

/// Compositor → client messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Answer to `Hello`.
    Welcome {
        /// The compositor's protocol version.
        version: u16,
        /// Screen width in pixels.
        screen_width: u32,
        /// Screen height in pixels.
        screen_height: u32,
        /// True when the desktop uses the dark theme.
        dark: bool,
        /// The desktop's accent colour ([`Settings::accent`]).
        accent: u8,
    },
    /// The content size the window must have, plus its state. Sent after creation, on every
    /// size/state change; during interactive resize at most once per client commit.
    Configure {
        /// Window id.
        window: u32,
        /// Content width.
        width: u32,
        /// Content height.
        height: u32,
        /// State bits ([`WindowStates`]).
        states: WindowStates,
    },
    /// The pointer entered the content area at `(x, y)` (content coordinates).
    PointerEnter {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
    },
    /// The pointer left the content area.
    PointerLeave {
        /// Window id.
        window: u32,
    },
    /// Pointer motion in content coordinates (also outside the content while a button
    /// pressed in it is held).
    PointerMotion {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
    },
    /// A button went down or up.
    PointerButton {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
        /// Which button.
        button: Button,
        /// Pressed or released.
        pressed: bool,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// Scrolling in pixels (positive `dy` = towards the end of the content).
    Scroll {
        /// Window id.
        window: u32,
        /// Pointer x.
        x: i32,
        /// Pointer y.
        y: i32,
        /// Horizontal delta.
        dx: i32,
        /// Vertical delta.
        dy: i32,
    },
    /// A key event for the focused window.
    Key {
        /// Window id.
        window: u32,
        /// Logical key.
        key: Key,
        /// Modifiers (after this event).
        mods: Modifiers,
        /// Pressed / repeat / released.
        state: KeyState,
        /// Text produced (layout, Shift, AltGr, Caps Lock and dead keys applied); `None` for
        /// releases, non-printing keys and while Ctrl, Alt or Logo is held.
        text: Option<char>,
    },
    /// The window gained keyboard focus.
    FocusIn {
        /// Window id.
        window: u32,
    },
    /// The window lost keyboard focus.
    FocusOut {
        /// Window id.
        window: u32,
    },
    /// The user asked to close the window (close button, Alt+F4).
    CloseRequested {
        /// Window id.
        window: u32,
    },
    /// The last commit is on screen: the client may draw and commit the next frame.
    FrameDone {
        /// Window id.
        window: u32,
        /// Presentation time (compositor monotonic clock, ms).
        time_ms: u64,
    },
    /// Clipboard contents (answer to `GetClipboard`).
    Clipboard {
        /// Text.
        text: String,
    },
    /// The desktop switched between light and dark, or changed its accent colour.
    ThemeChanged {
        /// True for dark.
        dark: bool,
        /// The accent colour ([`Settings::accent`]).
        accent: u8,
    },
    /// A request was rejected. Repeated errors get the client disconnected.
    Error {
        /// Why.
        code: ErrorCode,
        /// Window concerned (0 = none).
        window: u32,
    },
    /// The desktop settings: answer to [`Request::GetSettings`], then after every change.
    /// Carries only the version-1 fields (the others decode as their defaults).
    Settings {
        /// Current values.
        settings: Settings,
    },
    /// Every desktop setting: answer to [`Request::GetFullSettings`], then after every
    /// change.
    FullSettings {
        /// Current values.
        settings: Settings,
    },
    /// Answer to [`Request::VideoQuery`].
    VideoSupport {
        /// The display has a video plane: [`Request::VideoBuffer`] and
        /// [`Request::VideoShow`] work.
        ok: bool,
        /// The formats it takes ([`video_format_bit`]). Encoded after `ok`; a message without
        /// it (the first encoding) means I420 when `ok`.
        formats: u32,
    },
    /// Answer to [`Request::RemoteAudio`]: a connector channel to the remote desktop server
    /// (travels out-of-band), or none when the server is not running.
    RemoteAudio {
        /// The channel handle, if any.
        channel: Option<u32>,
    },
}

// ---------------------------------------------------------------------------------------------
// Errors

/// Why a message could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// No bytes.
    Empty,
    /// More than [`MAX_BYTES`] bytes or [`MAX_HANDLES`] handles.
    TooLarge,
    /// Unknown opcode.
    UnknownOpcode(u8),
    /// The message ended inside a field.
    Truncated,
    /// Bytes left after the last field.
    TrailingBytes,
    /// A string is not valid UTF-8.
    BadUtf8,
    /// A string or list is longer than its limit.
    TooLong,
    /// A field has an invalid value (bool not 0/1, unknown enum, invalid char).
    BadValue,
    /// Wrong number of handles for this message.
    HandleCount,
}

/// Why a message could not be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// A string exceeds its limit.
    TooLong,
}

// ---------------------------------------------------------------------------------------------
// Wire primitives

struct W<'a>(&'a mut Vec<u8>);

impl W<'_> {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }
    fn str(&mut self, s: &str, max: usize) -> Result<(), EncodeError> {
        if s.len() > max {
            return Err(EncodeError::TooLong);
        }
        self.u16(s.len() as u16);
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
    fn opt_char(&mut self, c: Option<char>) {
        self.u32(c.map_or(0, |c| c as u32));
    }
}

struct R<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self.b.get(self.pos..end).ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        let lo = self.u32()? as u64;
        let hi = self.u32()? as u64;
        Ok(lo | hi << 32)
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::BadValue),
        }
    }
    fn str(&mut self, max: usize) -> Result<String, DecodeError> {
        let n = self.u16()? as usize;
        if n > max {
            return Err(DecodeError::TooLong);
        }
        let s = core::str::from_utf8(self.take(n)?).map_err(|_| DecodeError::BadUtf8)?;
        Ok(String::from(s))
    }
    fn opt_char(&mut self) -> Result<Option<char>, DecodeError> {
        match self.u32()? {
            0 => Ok(None),
            v => char::from_u32(v).map(Some).ok_or(DecodeError::BadValue),
        }
    }
    fn end(&self) -> Result<(), DecodeError> {
        if self.pos == self.b.len() { Ok(()) } else { Err(DecodeError::TrailingBytes) }
    }
}

fn enum_from<T: Copy>(all: &[T], code: u8) -> Result<T, DecodeError> {
    all.get(code as usize).copied().ok_or(DecodeError::BadValue)
}

fn enum_code<T: Copy + PartialEq>(all: &[T], v: T) -> u8 {
    all.iter().position(|&x| x == v).unwrap_or(0) as u8
}

const KINDS: [WindowKind; 3] = [WindowKind::Normal, WindowKind::Dialog, WindowKind::Utility];
const STATES: [KeyState; 3] = [KeyState::Released, KeyState::Pressed, KeyState::Repeat];

impl Key {
    fn encode(self, w: &mut W<'_>) {
        let (tag, v): (u8, u32) = match self {
            Key::Char(c) => (0, c as u32),
            Key::Enter => (1, 0),
            Key::Escape => (2, 0),
            Key::Backspace => (3, 0),
            Key::Delete => (4, 0),
            Key::Tab => (5, 0),
            Key::Left => (6, 0),
            Key::Right => (7, 0),
            Key::Up => (8, 0),
            Key::Down => (9, 0),
            Key::Home => (10, 0),
            Key::End => (11, 0),
            Key::PageUp => (12, 0),
            Key::PageDown => (13, 0),
            Key::Insert => (14, 0),
            Key::F(n) => (15, n as u32),
            Key::Shift => (16, 0),
            Key::Ctrl => (17, 0),
            Key::Alt => (18, 0),
            Key::AltGr => (19, 0),
            Key::Logo => (20, 0),
            Key::CapsLock => (21, 0),
            Key::Menu => (22, 0),
            Key::PrintScreen => (23, 0),
            Key::Pause => (24, 0),
            Key::VolumeUp => (25, 0),
            Key::VolumeDown => (26, 0),
            Key::Mute => (27, 0),
            Key::Unknown(c) => (28, c as u32),
        };
        w.u8(tag);
        w.u32(v);
    }

    fn decode(r: &mut R<'_>) -> Result<Key, DecodeError> {
        let tag = r.u8()?;
        let v = r.u32()?;
        let plain = [
            Key::Enter,
            Key::Escape,
            Key::Backspace,
            Key::Delete,
            Key::Tab,
            Key::Left,
            Key::Right,
            Key::Up,
            Key::Down,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
            Key::Insert,
        ];
        let mods = [
            Key::Shift,
            Key::Ctrl,
            Key::Alt,
            Key::AltGr,
            Key::Logo,
            Key::CapsLock,
            Key::Menu,
            Key::PrintScreen,
            Key::Pause,
            Key::VolumeUp,
            Key::VolumeDown,
            Key::Mute,
        ];
        let need_zero = |k: Key| if v == 0 { Ok(k) } else { Err(DecodeError::BadValue) };
        match tag {
            0 => char::from_u32(v).map(Key::Char).ok_or(DecodeError::BadValue),
            1..=14 => need_zero(plain[tag as usize - 1]),
            15 if (1..=24).contains(&v) => Ok(Key::F(v as u8)),
            16..=27 => need_zero(mods[tag as usize - 16]),
            28 if v <= u16::MAX as u32 => Ok(Key::Unknown(v as u16)),
            _ => Err(DecodeError::BadValue),
        }
    }
}

impl Setting {
    fn encode(&self, w: &mut W<'_>) -> Result<(), EncodeError> {
        match self {
            Setting::Dark(v) => {
                w.u8(0);
                w.bool(*v);
            }
            Setting::Layout(v) => {
                w.u8(1);
                w.str(v, MAX_LAYOUT_NAME)?;
            }
            Setting::TzMinutes(v) => {
                w.u8(2);
                w.i32(*v);
            }
            Setting::ReduceMotion(v) => {
                w.u8(3);
                w.bool(*v);
            }
            Setting::Clock24h(v) => {
                w.u8(4);
                w.bool(*v);
            }
            Setting::Scale(v) => {
                w.u8(5);
                w.u16(*v);
            }
            Setting::Resolution { w: width, h } => {
                w.u8(6);
                w.u16(*width);
                w.u16(*h);
            }
            Setting::SoundOutput(v) => {
                w.u8(7);
                w.u8(*v);
            }
            Setting::Volume(v) => {
                w.u8(8);
                w.u8(*v);
            }
            Setting::Wallpaper(v) => {
                w.u8(9);
                w.str(v, MAX_WALLPAPER_NAME)?;
            }
            Setting::WallpaperMinutes(v) => {
                w.u8(10);
                w.u16(*v);
            }
            Setting::WindowStyle(v) => {
                w.u8(11);
                w.u8(*v);
            }
            Setting::DockPins(v) => {
                w.u8(12);
                w.str(v, MAX_DOCK_PINS)?;
            }
            Setting::Accent(v) => {
                w.u8(13);
                w.u8(*v);
            }
            Setting::GpuAnim(v) => {
                w.u8(14);
                w.bool(*v);
            }
            Setting::Mirror(v) => {
                w.u8(15);
                w.bool(*v);
            }
            Setting::ScreenSide(v) => {
                w.u8(16);
                w.u8(*v);
            }
        }
        Ok(())
    }

    fn decode(r: &mut R<'_>) -> Result<Setting, DecodeError> {
        Ok(match r.u8()? {
            0 => Setting::Dark(r.bool()?),
            1 => Setting::Layout(r.str(MAX_LAYOUT_NAME)?),
            2 => Setting::TzMinutes(r.i32()?),
            3 => Setting::ReduceMotion(r.bool()?),
            4 => Setting::Clock24h(r.bool()?),
            5 => Setting::Scale(r.u16()?),
            6 => Setting::Resolution { w: r.u16()?, h: r.u16()? },
            7 => Setting::SoundOutput(r.u8()?),
            8 => Setting::Volume(r.u8()?),
            9 => Setting::Wallpaper(r.str(MAX_WALLPAPER_NAME)?),
            10 => Setting::WallpaperMinutes(r.u16()?),
            11 => Setting::WindowStyle(r.u8()?),
            12 => Setting::DockPins(r.str(MAX_DOCK_PINS)?),
            13 => Setting::Accent(r.u8()?),
            14 => Setting::GpuAnim(r.bool()?),
            15 => Setting::Mirror(r.bool()?),
            16 => Setting::ScreenSide(r.u8()?),
            _ => return Err(DecodeError::BadValue),
        })
    }
}

fn check_sizes(bytes: &[u8], handles: &[u32]) -> Result<(), DecodeError> {
    if bytes.is_empty() {
        return Err(DecodeError::Empty);
    }
    if bytes.len() > MAX_BYTES || handles.len() > MAX_HANDLES {
        return Err(DecodeError::TooLarge);
    }
    Ok(())
}

fn no_handles(handles: &[u32]) -> Result<(), DecodeError> {
    if handles.is_empty() { Ok(()) } else { Err(DecodeError::HandleCount) }
}

impl Request {
    /// Encodes the message: `bytes` and `handles` are cleared and filled (their capacity is
    /// reused, so a long-lived pair of buffers makes encoding allocation-free).
    pub fn encode(&self, bytes: &mut Vec<u8>, handles: &mut Vec<u32>) -> Result<(), EncodeError> {
        bytes.clear();
        handles.clear();
        let mut w = W(bytes);
        match self {
            Request::Hello { version, app_name, icon } => {
                w.u8(1);
                w.u16(*version);
                w.str(app_name, MAX_NAME)?;
                w.u16(*icon);
            }
            Request::CreateWindow {
                window,
                kind,
                parent,
                flags,
                title,
                width,
                height,
                min_width,
                min_height,
                max_width,
                max_height,
            } => {
                w.u8(2);
                w.u32(*window);
                w.u8(enum_code(&KINDS, *kind));
                w.u32(*parent);
                w.u32(flags.0);
                w.str(title, MAX_TITLE)?;
                for v in [width, height, min_width, min_height, max_width, max_height] {
                    w.u32(*v);
                }
            }
            Request::DestroyWindow { window } => {
                w.u8(3);
                w.u32(*window);
            }
            Request::AttachBuffer { window, buffer, width, height, stride } => {
                w.u8(4);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
                w.u32(*stride);
                handles.push(*buffer);
            }
            Request::Commit { window, damage } => {
                w.u8(5);
                w.u32(*window);
                w.u8(damage.len);
                for r in damage.rects() {
                    w.i32(r.x);
                    w.i32(r.y);
                    w.i32(r.w);
                    w.i32(r.h);
                }
            }
            Request::SetTitle { window, title } => {
                w.u8(6);
                w.u32(*window);
                w.str(title, MAX_TITLE)?;
            }
            Request::SetSizeLimits { window, min_width, min_height, max_width, max_height } => {
                w.u8(7);
                w.u32(*window);
                for v in [min_width, min_height, max_width, max_height] {
                    w.u32(*v);
                }
            }
            Request::SetCursor { window, shape } => {
                w.u8(8);
                w.u32(*window);
                w.u8(shape.code());
            }
            Request::Minimize { window } => {
                w.u8(9);
                w.u32(*window);
            }
            Request::SetMaximized { window, on } => {
                w.u8(10);
                w.u32(*window);
                w.bool(*on);
            }
            Request::SetFullscreen { window, on } => {
                w.u8(11);
                w.u32(*window);
                w.bool(*on);
            }
            Request::StartMove { window } => {
                w.u8(12);
                w.u32(*window);
            }
            Request::StartResize { window, edges } => {
                w.u8(13);
                w.u32(*window);
                w.u8(edges.0);
            }
            Request::SetClipboard { text } => {
                w.u8(14);
                w.str(text, MAX_CLIPBOARD)?;
            }
            Request::GetClipboard => w.u8(15),
            Request::GetSettings => w.u8(16),
            Request::SetSetting { setting } => {
                w.u8(17);
                setting.encode(&mut w)?;
            }
            Request::GetFullSettings => w.u8(18),
            Request::SetSize { window, width, height } => {
                w.u8(19);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
            }
            Request::VideoQuery => w.u8(20),
            Request::VideoBuffer { window, index, buffer, width, height, offsets, pitches, bt709, format } => {
                w.u8(21);
                w.u32(*window);
                w.u8(*index);
                w.u32(*width);
                w.u32(*height);
                for v in offsets.iter().chain(pitches.iter()) {
                    w.u32(*v);
                }
                w.bool(*bt709);
                w.u8(*format);
                handles.push(*buffer);
            }
            Request::VideoShow { window, slot, index, area, crop } => {
                w.u8(22);
                w.u32(*window);
                w.u8(*index);
                w.u8(*slot);
                for r in [area, crop] {
                    w.i32(r.x);
                    w.i32(r.y);
                    w.i32(r.w);
                    w.i32(r.h);
                }
            }
            Request::VideoStop { window } => {
                w.u8(23);
                w.u32(*window);
            }
            Request::ReloadRemoteDesktop => w.u8(24),
            Request::RemoteAudio => w.u8(25),
        }
        Ok(())
    }

    /// Decodes a message. Total: any input gives `Ok` or `Err`, never a panic.
    pub fn decode(bytes: &[u8], handles: &[u32]) -> Result<Request, DecodeError> {
        check_sizes(bytes, handles)?;
        let mut r = R { b: bytes, pos: 1 };
        let op = bytes[0];
        if op != 4 && op != 21 {
            no_handles(handles)?;
        }
        let m = match op {
            1 => Request::Hello { version: r.u16()?, app_name: r.str(MAX_NAME)?, icon: r.u16()? },
            2 => {
                let window = r.u32()?;
                let kind = enum_from(&KINDS, r.u8()?)?;
                let parent = r.u32()?;
                let flags = WindowFlags(r.u32()?);
                let title = r.str(MAX_TITLE)?;
                Request::CreateWindow {
                    window,
                    kind,
                    parent,
                    flags,
                    title,
                    width: r.u32()?,
                    height: r.u32()?,
                    min_width: r.u32()?,
                    min_height: r.u32()?,
                    max_width: r.u32()?,
                    max_height: r.u32()?,
                }
            }
            3 => Request::DestroyWindow { window: r.u32()? },
            4 => {
                if handles.len() != 1 {
                    return Err(DecodeError::HandleCount);
                }
                Request::AttachBuffer {
                    window: r.u32()?,
                    buffer: handles[0],
                    width: r.u32()?,
                    height: r.u32()?,
                    stride: r.u32()?,
                }
            }
            5 => {
                let window = r.u32()?;
                let n = r.u8()? as usize;
                if n > MAX_DAMAGE_RECTS {
                    return Err(DecodeError::TooLong);
                }
                let mut damage = Damage::new();
                for slot in &mut damage.rects[..n] {
                    *slot = Rect::new(r.i32()?, r.i32()?, r.i32()?, r.i32()?);
                }
                damage.len = n as u8;
                Request::Commit { window, damage }
            }
            6 => Request::SetTitle { window: r.u32()?, title: r.str(MAX_TITLE)? },
            7 => Request::SetSizeLimits {
                window: r.u32()?,
                min_width: r.u32()?,
                min_height: r.u32()?,
                max_width: r.u32()?,
                max_height: r.u32()?,
            },
            8 => Request::SetCursor {
                window: r.u32()?,
                shape: CursorShape::from_code(r.u8()?).ok_or(DecodeError::BadValue)?,
            },
            9 => Request::Minimize { window: r.u32()? },
            10 => Request::SetMaximized { window: r.u32()?, on: r.bool()? },
            11 => Request::SetFullscreen { window: r.u32()?, on: r.bool()? },
            12 => Request::StartMove { window: r.u32()? },
            13 => {
                let window = r.u32()?;
                let e = r.u8()?;
                if e & !0x0F != 0 {
                    return Err(DecodeError::BadValue);
                }
                Request::StartResize { window, edges: Edges(e) }
            }
            14 => Request::SetClipboard { text: r.str(MAX_CLIPBOARD)? },
            15 => Request::GetClipboard,
            16 => Request::GetSettings,
            17 => Request::SetSetting { setting: Setting::decode(&mut r)? },
            18 => Request::GetFullSettings,
            19 => Request::SetSize { window: r.u32()?, width: r.u32()?, height: r.u32()? },
            20 => Request::VideoQuery,
            21 => {
                if handles.len() != 1 {
                    return Err(DecodeError::HandleCount);
                }
                let window = r.u32()?;
                let index = r.u8()?;
                if index >= MAX_VIDEO_BUFFERS {
                    return Err(DecodeError::BadValue);
                }
                let (width, height) = (r.u32()?, r.u32()?);
                let offsets = [r.u32()?, r.u32()?, r.u32()?];
                let pitches = [r.u32()?, r.u32()?, r.u32()?];
                let bt709 = r.bool()?;
                let format = r.u8()?;
                if format > VIDEO_NV12 {
                    return Err(DecodeError::BadValue);
                }
                Request::VideoBuffer { window, index, buffer: handles[0], width, height, offsets, pitches, bt709, format }
            }
            22 => {
                let window = r.u32()?;
                let index = r.u8()?;
                let slot = r.u8()?;
                if index >= MAX_VIDEO_BUFFERS || slot >= MAX_VIDEO_SLOTS {
                    return Err(DecodeError::BadValue);
                }
                let area = Rect::new(r.i32()?, r.i32()?, r.i32()?, r.i32()?);
                let crop = Rect::new(r.i32()?, r.i32()?, r.i32()?, r.i32()?);
                Request::VideoShow { window, slot, index, area, crop }
            }
            23 => Request::VideoStop { window: r.u32()? },
            24 => Request::ReloadRemoteDesktop,
            25 => Request::RemoteAudio,
            op => return Err(DecodeError::UnknownOpcode(op)),
        };
        r.end()?;
        Ok(m)
    }
}

impl Event {
    /// The window this event is about, if any.
    pub fn window(&self) -> Option<u32> {
        match self {
            Event::Configure { window, .. }
            | Event::PointerEnter { window, .. }
            | Event::PointerLeave { window }
            | Event::PointerMotion { window, .. }
            | Event::PointerButton { window, .. }
            | Event::Scroll { window, .. }
            | Event::Key { window, .. }
            | Event::FocusIn { window }
            | Event::FocusOut { window }
            | Event::CloseRequested { window }
            | Event::FrameDone { window, .. } => Some(*window),
            Event::Error { window, .. } if *window != 0 => Some(*window),
            _ => None,
        }
    }

    /// Encodes the message (no handles are ever sent to clients; `handles` is cleared).
    pub fn encode(&self, bytes: &mut Vec<u8>, handles: &mut Vec<u32>) -> Result<(), EncodeError> {
        bytes.clear();
        handles.clear();
        let mut w = W(bytes);
        match self {
            Event::Welcome { version, screen_width, screen_height, dark, accent } => {
                w.u8(1);
                w.u16(*version);
                w.u32(*screen_width);
                w.u32(*screen_height);
                w.bool(*dark);
                w.u8(*accent);
            }
            Event::Configure { window, width, height, states } => {
                w.u8(2);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
                w.u8(states.0);
            }
            Event::PointerEnter { window, x, y } => {
                w.u8(3);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
            }
            Event::PointerLeave { window } => {
                w.u8(4);
                w.u32(*window);
            }
            Event::PointerMotion { window, x, y } => {
                w.u8(5);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
            }
            Event::PointerButton { window, x, y, button, pressed, mods } => {
                w.u8(6);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
                w.u8(enum_code(&Button::ALL, *button));
                w.bool(*pressed);
                w.u8(mods.0);
            }
            Event::Scroll { window, x, y, dx, dy } => {
                w.u8(7);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
                w.i32(*dx);
                w.i32(*dy);
            }
            Event::Key { window, key, mods, state, text } => {
                w.u8(8);
                w.u32(*window);
                key.encode(&mut w);
                w.u8(mods.0);
                w.u8(enum_code(&STATES, *state));
                w.opt_char(*text);
            }
            Event::FocusIn { window } => {
                w.u8(9);
                w.u32(*window);
            }
            Event::FocusOut { window } => {
                w.u8(10);
                w.u32(*window);
            }
            Event::CloseRequested { window } => {
                w.u8(11);
                w.u32(*window);
            }
            Event::FrameDone { window, time_ms } => {
                w.u8(12);
                w.u32(*window);
                w.u64(*time_ms);
            }
            Event::Clipboard { text } => {
                w.u8(13);
                w.str(text, MAX_CLIPBOARD)?;
            }
            Event::ThemeChanged { dark, accent } => {
                w.u8(14);
                w.bool(*dark);
                w.u8(*accent);
            }
            Event::Error { code, window } => {
                w.u8(15);
                w.u8(enum_code(&ErrorCode::ALL, *code));
                w.u32(*window);
            }
            Event::Settings { settings } => {
                w.u8(16);
                w.bool(settings.dark);
                w.str(&settings.layout, MAX_LAYOUT_NAME)?;
                w.i32(settings.tz_minutes);
                w.bool(settings.reduce_motion);
                w.bool(settings.clock_24h);
            }
            Event::FullSettings { settings } => {
                w.u8(17);
                w.bool(settings.dark);
                w.str(&settings.layout, MAX_LAYOUT_NAME)?;
                w.i32(settings.tz_minutes);
                w.bool(settings.reduce_motion);
                w.bool(settings.clock_24h);
                w.u16(settings.scale);
                w.u16(settings.resolution.width);
                w.u16(settings.resolution.height);
                w.u16(settings.boot_resolution.width);
                w.u16(settings.boot_resolution.height);
                w.bool(settings.fixed_resolution);
                if settings.modes.len() > MAX_DISPLAY_MODES {
                    return Err(EncodeError::TooLong);
                }
                w.u8(settings.modes.len() as u8);
                for m in &settings.modes {
                    w.u16(m.width);
                    w.u16(m.height);
                }
                w.u8(settings.sound_output);
                w.u8(settings.volume);
                w.str(&settings.wallpaper, MAX_WALLPAPER_NAME)?;
                w.u16(settings.wallpaper_minutes);
                w.u8(settings.window_style);
                w.str(&settings.dock_pins, MAX_DOCK_PINS)?;
                w.u8(settings.accent);
                w.bool(settings.gpu_anim);
                w.bool(settings.gpu_anim_available);
                w.bool(settings.mirror);
                w.u8(settings.screen_side);
                w.u8(settings.screens);
            }
            Event::VideoSupport { ok, formats } => {
                w.u8(18);
                w.bool(*ok);
                w.u32(*formats);
            }
            Event::RemoteAudio { channel } => {
                w.u8(19);
                w.bool(channel.is_some());
                handles.extend(channel.iter());
            }
        }
        Ok(())
    }

    /// Decodes a message. Total: any input gives `Ok` or `Err`, never a panic.
    pub fn decode(bytes: &[u8], handles: &[u32]) -> Result<Event, DecodeError> {
        check_sizes(bytes, handles)?;
        if bytes[0] != 19 {
            no_handles(handles)?;
        }
        let mut r = R { b: bytes, pos: 1 };
        let m = match bytes[0] {
            1 => Event::Welcome {
                version: r.u16()?,
                screen_width: r.u32()?,
                screen_height: r.u32()?,
                dark: r.bool()?,
                accent: r.u8()?,
            },
            2 => Event::Configure {
                window: r.u32()?,
                width: r.u32()?,
                height: r.u32()?,
                states: WindowStates(r.u8()?),
            },
            3 => Event::PointerEnter { window: r.u32()?, x: r.i32()?, y: r.i32()? },
            4 => Event::PointerLeave { window: r.u32()? },
            5 => Event::PointerMotion { window: r.u32()?, x: r.i32()?, y: r.i32()? },
            6 => Event::PointerButton {
                window: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
                button: enum_from(&Button::ALL, r.u8()?)?,
                pressed: r.bool()?,
                mods: Modifiers(r.u8()?),
            },
            7 => Event::Scroll { window: r.u32()?, x: r.i32()?, y: r.i32()?, dx: r.i32()?, dy: r.i32()? },
            8 => Event::Key {
                window: r.u32()?,
                key: Key::decode(&mut r)?,
                mods: Modifiers(r.u8()?),
                state: enum_from(&STATES, r.u8()?)?,
                text: r.opt_char()?,
            },
            9 => Event::FocusIn { window: r.u32()? },
            10 => Event::FocusOut { window: r.u32()? },
            11 => Event::CloseRequested { window: r.u32()? },
            12 => Event::FrameDone { window: r.u32()?, time_ms: r.u64()? },
            13 => Event::Clipboard { text: r.str(MAX_CLIPBOARD)? },
            14 => Event::ThemeChanged { dark: r.bool()?, accent: r.u8()? },
            15 => Event::Error { code: enum_from(&ErrorCode::ALL, r.u8()?)?, window: r.u32()? },
            16 => Event::Settings {
                settings: Settings {
                    dark: r.bool()?,
                    layout: r.str(MAX_LAYOUT_NAME)?,
                    tz_minutes: r.i32()?,
                    reduce_motion: r.bool()?,
                    clock_24h: r.bool()?,
                    ..Settings::default()
                },
            },
            17 => Event::FullSettings {
                settings: Settings {
                    dark: r.bool()?,
                    layout: r.str(MAX_LAYOUT_NAME)?,
                    tz_minutes: r.i32()?,
                    reduce_motion: r.bool()?,
                    clock_24h: r.bool()?,
                    scale: r.u16()?,
                    resolution: Resolution::new(r.u16()?, r.u16()?),
                    boot_resolution: Resolution::new(r.u16()?, r.u16()?),
                    fixed_resolution: r.bool()?,
                    modes: {
                        let n = r.u8()? as usize;
                        if n > MAX_DISPLAY_MODES {
                            return Err(DecodeError::TooLong);
                        }
                        let mut v = Vec::with_capacity(n);
                        for _ in 0..n {
                            v.push(Resolution::new(r.u16()?, r.u16()?));
                        }
                        v
                    },
                    sound_output: r.u8()?,
                    volume: r.u8()?,
                    wallpaper: r.str(MAX_WALLPAPER_NAME)?,
                    wallpaper_minutes: r.u16()?,
                    window_style: r.u8()?,
                    dock_pins: r.str(MAX_DOCK_PINS)?,
                    accent: r.u8()?,
                    gpu_anim: r.bool()?,
                    gpu_anim_available: r.bool()?,
                    mirror: r.bool()?,
                    screen_side: r.u8()?,
                    screens: r.u8()?,
                },
            },
            18 => {
                let ok = r.bool()?;
                // The formats came later: their absence is the first encoding's I420.
                let formats = if r.pos < r.b.len() {
                    r.u32()?
                } else if ok {
                    video_format_bit(VIDEO_I420)
                } else {
                    0
                };
                Event::VideoSupport { ok, formats }
            }
            19 => {
                let ok = r.bool()?;
                if handles.len() != ok as usize {
                    return Err(DecodeError::HandleCount);
                }
                Event::RemoteAudio {
                    channel: handles.first().copied(),
                }
            }
            op => return Err(DecodeError::UnknownOpcode(op)),
        };
        r.end()?;
        Ok(m)
    }
}

/// The desktop mirror protocol between the compositor and the remote desktop server.
pub mod mirror;

#[cfg(test)]
mod tests;
