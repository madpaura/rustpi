//! The desktop's wallpaper: which one is chosen, the picture the host is loading, the
//! cross-fade to a new one and the slideshow's timer.
//!
//! Built-in wallpapers are drawn here at once (a few ms). A picture ([`vibe_proto::WALLPAPER_DIR`])
//! is loaded by the host off the frame loop ([`HostAction::LoadWallpaper`], then
//! [`Engine::wallpaper_loaded`]): until it arrives the old wallpaper stays (at startup, a plain
//! colour), and one that cannot be read gives way to the built-in default, without saving that.
//! A new wallpaper fades in over [`FADE_MS`] unless motion is reduced. The slideshow
//! ([`vibe_proto::Settings::wallpaper_minutes`]) asks the host for the next one
//! ([`HostAction::NextWallpaper`]) every so many minutes after the last change.

use alloc::string::String;

use vibe_gfx::{Size, Surface};

use crate::engine::Engine;
use crate::HostAction;

/// How long a new wallpaper takes to fade in.
pub const FADE_MS: u64 = 400;

/// The wallpaper's state (the picture on screen is [`Engine::wallpaper`]).
pub(crate) struct Wall {
    /// The setting: a built-in id or a picture's path.
    pub(crate) name: String,
    /// Slideshow interval (0: never).
    pub(crate) minutes: u16,
    /// The built-in shown when a picture cannot be read.
    pub(crate) default: &'static str,
    /// The picture the host is loading, and for which screen size.
    pending: Option<(String, Size)>,
    /// A cross-fade: from, to, start (ms).
    fade: Option<(Surface<'static>, Surface<'static>, u64)>,
    /// When the slideshow next moves on (ms).
    next_change: Option<u64>,
    /// The plain colour of startup is on the screen (no wallpaper yet).
    placeholder: bool,
}

impl Wall {
    pub(crate) fn new(name: &str, minutes: u16, identity: Option<vibe_brand::Identity>) -> Wall {
        let default = identity.map_or(vibe_proto::BUILTIN_WALLPAPERS[0], |i| i.wallpaper());
        let name = if vibe_proto::wallpaper_ok(name) { name } else { default };
        Wall {
            name: String::from(name),
            minutes: minutes.min(vibe_proto::MAX_WALLPAPER_MINUTES),
            default,
            pending: None,
            fade: None,
            next_change: None,
            placeholder: false,
        }
    }

    pub(crate) fn fading(&self) -> bool {
        self.fade.is_some()
    }

    pub(crate) fn next_change(&self) -> Option<u64> {
        self.next_change
    }
}

/// A plain colour close to the default wallpaper, shown while the first picture loads.
fn placeholder(size: Size, default: &str, dark: bool) -> Surface<'static> {
    // The RustPi wallpapers' ground (the same in both themes), Lagoon's dark and light.
    let c = if !vibe_brand::wallpapers::follows_theme(default) {
        vibe_brand::palette::FORGE.0
    } else if dark {
        0xff0a_1d24
    } else {
        0xffcd_e6e3
    };
    let mut s = Surface::new(size.w, size.h);
    s.pixels_mut().fill(c);
    s
}

/// `a` → `b` by `k` / 256 (opaque pixels), two channels at a time.
fn blend(a: u32, b: u32, k: u32) -> u32 {
    let j = 256 - k;
    let rb = ((a & 0x00ff_00ff) * j + (b & 0x00ff_00ff) * k) >> 8 & 0x00ff_00ff;
    let g = ((a & 0x0000_ff00) * j + (b & 0x0000_ff00) * k) >> 8 & 0x0000_ff00;
    0xff00_0000 | rb | g
}

impl Engine {
    /// A built-in wallpaper at the screen's size.
    fn builtin_wallpaper(&self, id: &str) -> Surface<'static> {
        let mut cache = vibe_gfx::GlyphCache::new(1 << 20);
        let mut f = vibe_brand::Fonts {
            sans: self.fonts.ui,
            mono: self.fonts.mono,
            cache: &mut cache,
        };
        vibe_brand::wallpapers::render_builtin(id, self.screen, self.look.dark, &mut f)
    }

    /// The first wallpaper (from [`Engine::new`]): a built-in one drawn now, or a picture
    /// requested from the host with a plain colour meanwhile.
    pub(crate) fn initial_wallpaper(&mut self) {
        self.frost_dirty = true;
        let name = self.wall.name.clone();
        if vibe_proto::wallpaper_picture(&name).is_some() {
            self.wallpaper = placeholder(self.screen, self.wall.default, self.look.dark);
            self.wall.placeholder = true;
            self.request_picture(&name);
        } else {
            self.wallpaper = self.builtin_wallpaper(&name);
        }
        self.arm_slideshow();
    }

    fn request_picture(&mut self, path: &str) {
        self.wall.pending = Some((String::from(path), self.screen));
        self.actions.push_back(HostAction::LoadWallpaper { path: String::from(path), size: self.screen });
    }

    fn arm_slideshow(&mut self) {
        self.wall.next_change = (self.wall.minutes > 0).then(|| self.now + self.wall.minutes as u64 * 60_000);
    }

    /// Shows wallpaper `name` (valid): a built-in one at once, a picture once the host has
    /// loaded it. Restarts the slideshow's wait.
    fn show_wallpaper(&mut self, name: &str) {
        self.wall.name = String::from(name);
        if vibe_proto::wallpaper_picture(name).is_some() {
            self.request_picture(name);
        } else {
            self.wall.pending = None;
            let s = self.builtin_wallpaper(name);
            self.fade_to(s);
        }
        self.arm_slideshow();
    }

    /// Replaces the wallpaper by `s` (screen-sized), fading unless motion is reduced.
    fn fade_to(&mut self, s: Surface<'static>) {
        self.frost_dirty = true;
        // Before the first frame (the picture arrived during the boot animation) there is
        // nothing on the screen to fade from.
        let first = self.last_frame.is_none();
        self.wall.placeholder = false;
        if self.reduce_motion || first {
            self.wall.fade = None;
            self.wallpaper = s;
        } else {
            // Fading from what is on the screen now, a fade in progress included.
            let from = core::mem::replace(&mut self.wallpaper, Surface::new(self.screen.w, self.screen.h));
            self.wallpaper.pixels_mut().copy_from_slice(from.pixels());
            self.wall.fade = Some((from, s, self.now));
        }
        self.damage_all();
    }

    /// Advances a cross-fade to `now` (from [`Engine::render`]).
    pub(crate) fn step_wallpaper(&mut self, now: u64) {
        let Some((from, to, start)) = &self.wall.fade else { return };
        self.frost_dirty = true;
        let t = now.saturating_sub(*start);
        if t >= FADE_MS || from.size() != to.size() || to.size() != self.wallpaper.size() {
            let (_, to, _) = self.wall.fade.take().unwrap();
            self.wallpaper = to;
        } else {
            // Smoothstep, so the fade starts and ends gently.
            let x = t as f32 / FADE_MS as f32;
            let k = ((x * x * (3.0 - 2.0 * x)) * 256.0) as u32;
            for ((d, &a), &b) in self.wallpaper.pixels_mut().iter_mut().zip(from.pixels()).zip(to.pixels()) {
                *d = blend(a, b, k);
            }
        }
        self.damage_all();
    }

    /// The host loaded (or could not load: `None`) the picture asked for by
    /// [`HostAction::LoadWallpaper`]. Results that are no longer wanted (another wallpaper
    /// chosen meanwhile, the screen resized) are ignored: returns whether it was used.
    pub fn wallpaper_loaded(&mut self, now: u64, path: &str, size: Size, picture: Option<Surface<'static>>) -> bool {
        self.now = self.now.max(now);
        if self.wall.pending.as_ref().is_none_or(|(p, s)| p != path || *s != size) || size != self.screen {
            return false;
        }
        self.wall.pending = None;
        match picture {
            Some(s) if s.size() == self.screen => self.fade_to(s),
            _ => {
                // Unreadable (gone, damaged, not a PNG): the default instead, not saved, so
                // the picture is tried again next time.
                let d = self.wall.default;
                self.wall.name = String::from(d);
                let s = self.builtin_wallpaper(d);
                self.fade_to(s);
                self.broadcast_settings();
            }
        }
        true
    }

    /// The slideshow's next wallpaper, chosen by the host after [`HostAction::NextWallpaper`]
    /// (not saved). Invalid names are ignored.
    pub fn rotate_wallpaper(&mut self, name: &str) {
        if !vibe_proto::wallpaper_ok(name) {
            return;
        }
        if name != self.wall.name {
            self.show_wallpaper(name);
            self.broadcast_settings();
        }
    }

    /// The slideshow's timer (from [`Engine::tick`]).
    pub(crate) fn tick_wallpaper(&mut self) {
        if self.wall.next_change.is_some_and(|t| self.now >= t) {
            // Re-armed now: if the host finds nothing else to show, it asks again later.
            self.arm_slideshow();
            self.actions.push_back(HostAction::NextWallpaper { current: self.wall.name.clone() });
        }
    }

    /// [`vibe_proto::Setting::Wallpaper`]: returns whether it changed (false for an invalid name
    /// too: the caller tells them apart).
    pub(crate) fn set_wallpaper(&mut self, name: &str) -> bool {
        if name == self.wall.name {
            return false;
        }
        self.show_wallpaper(name);
        self.broadcast_settings();
        true
    }

    /// [`vibe_proto::Setting::WallpaperMinutes`].
    pub(crate) fn set_wallpaper_minutes(&mut self, m: u16) -> bool {
        if m == self.wall.minutes {
            return false;
        }
        self.wall.minutes = m;
        self.arm_slideshow();
        self.broadcast_settings();
        true
    }

    /// After a mode change: built-in ones are redrawn, a picture is scaled from the old one at
    /// once and loaded again at the new size.
    pub(crate) fn wallpaper_resized(&mut self) {
        self.frost_dirty = true;
        self.wall.fade = None;
        let name = self.wall.name.clone();
        if vibe_proto::wallpaper_picture(&name).is_some() {
            self.wallpaper = if self.wall.placeholder {
                placeholder(self.screen, self.wall.default, self.look.dark)
            } else {
                vibe_gfx::resample::cover(&self.wallpaper.view(), self.screen)
            };
            self.request_picture(&name);
        } else {
            self.wallpaper = self.builtin_wallpaper(&name);
        }
    }

    /// After a theme change: Lagoon and Ember have a light and a dark version.
    pub(crate) fn wallpaper_theme_changed(&mut self) {
        self.frost_dirty = true;
        let name = self.wall.name.clone();
        if vibe_proto::wallpaper_picture(&name).is_none() && vibe_brand::wallpapers::follows_theme(&name) {
            self.wall.fade = None;
            self.wallpaper = self.builtin_wallpaper(&name);
        } else if self.wall.placeholder {
            // Still waiting for the first picture: the plain colour follows the theme.
            self.wallpaper = placeholder(self.screen, self.wall.default, self.look.dark);
        }
    }
}
