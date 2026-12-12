//! The window's own settings, `/data/etc/cctv-ui.conf` (`key = value` lines): the last view,
//! pan/tilt speed, the panel's place, sound, kiosk mode. Unknown or bad lines are ignored:
//! defaults hold.

use alloc::format;
use alloc::string::String;

pub const PATH: &str = "/data/etc/cctv-ui.conf";
/// The boot-time app list (see the compositor): CCTV's line in it is kiosk mode.
pub const AUTOSTART: &str = "/data/etc/autostart";
pub const COMMAND: &str = "/bin/cctv";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prefs {
    /// The enlarged camera's id, `None` for the grid.
    pub view: Option<u32>,
    /// Pan/tilt speed, percent (10..=100).
    pub speed: u32,
    pub panel: bool,
    /// The pan/tilt panel's top-left, canvas coordinates.
    pub panel_at: Option<(i32, i32)>,
    /// Sound of the enlarged camera.
    pub sound: bool,
    /// Start fullscreen on the grid (with the desktop, see [`AUTOSTART`]).
    pub kiosk: bool,
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs { view: None, speed: 50, panel: true, panel_at: None, sound: false, kiosk: false }
    }
}

pub fn parse(text: &str) -> Prefs {
    let mut p = Prefs::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        let yes = v == "yes";
        match k {
            "view" => p.view = v.parse().ok(),
            "speed" => p.speed = v.parse().ok().filter(|s| (10..=100).contains(s)).unwrap_or(p.speed),
            "panel" => p.panel = yes,
            "panel_at" => {
                p.panel_at = v.split_once(',').and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)));
            }
            "sound" => p.sound = yes,
            "kiosk" => p.kiosk = yes,
            _ => {}
        }
    }
    p
}

pub fn write(p: &Prefs) -> String {
    let yn = |b: bool| if b { "yes" } else { "no" };
    let mut s = String::from("# The CCTV window's settings (written by it).\n");
    s.push_str(&format!("view = {}\n", p.view.map_or(String::from("grid"), |v| format!("{v}"))));
    s.push_str(&format!("speed = {}\npanel = {}\n", p.speed, yn(p.panel)));
    if let Some((x, y)) = p.panel_at {
        s.push_str(&format!("panel_at = {x},{y}\n"));
    }
    s.push_str(&format!("sound = {}\nkiosk = {}\n", yn(p.sound), yn(p.kiosk)));
    s
}

/// `autostart` with CCTV's line added or removed (other lines kept as they are).
pub fn autostart(text: &str, on: bool) -> String {
    let mut out = String::new();
    for l in text.lines().filter(|l| l.trim() != COMMAND) {
        out.push_str(l);
        out.push('\n');
    }
    if on {
        out.push_str(COMMAND);
        out.push('\n');
    }
    out
}
