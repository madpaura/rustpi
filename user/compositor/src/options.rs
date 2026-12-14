//! Configuration: boot options (forwarded by init from the kernel command line) and the
//! launcher's app list (`/etc/apps.conf`).

use alloc::vec::Vec;

use vibe_rt::println;
use vibe_wm::AppEntry;

/// Where the launcher's app list lives in the system image.
pub const APPS_CONF: &str = "/etc/apps.conf";

/// Desktop options. Unknown tokens are ignored (init forwards the whole kernel command line).
/// The desktop *settings* tokens (`kbd=`, `theme=`, `tz=`, `hosttz=`, `reducemotion`,
/// `clock=`, `scale=`, `res=`) are read by [`vibe_wm::prefs::Overrides`]: they override the preferences file
/// for this boot (see `prefs.rs`).
///
/// | token | effect |
/// |---|---|
/// | `swcursor` | draw the pointer into the framebuffer (screenshots show it) |
/// | `perf` | log frame / latency statistics every few seconds |
/// | `perfpanel` | (measurement) offset every other CPU sample so each status period repaints the panel's gauges: with `perf`, one panel-tick frame per 2 s window |
/// | `perfpointer` | (measurement) a few seconds after the first frame, move the pointer along a rectangle at 125 Hz through the input decoder (4 s), then again while the launcher opens and closes (4 s); one summary line per phase (pointer latency, frames per second, missed vertical syncs) |
/// | `perfapp=NAME:ARG` | (measurement) once the first frame is on screen, start the apps-list entry NAME (its name or its program's file name) with the one argument ARG and the capabilities `apps.conf` gives it, as the launcher would (`perfapp=video:/lib/video-test/film720.mp4`) |
/// | `nolatch` | (measurement) on a display whose presents complete at a vertical sync, start frames at once instead of just before the sync (the old pacing, for comparisons) |
/// | `wmlog` | log the window list (geometry, state) whenever it changes (tests) |
/// | `debugkeys` | Ctrl+Alt+Shift+F12 crashes the compositor on purpose (restart tests) |
/// | `gpuanim=off` | animate windows on the CPU even where the display could (`animplanes`) |
///
/// The board's identity (the raspberry or the banana, `vibe_brand::Identity`) is not an option:
/// it comes from the board's model ([`identity`]); `wallpaper=rustpi|banana` names it only where
/// the model does not (QEMU).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// `bootanim`: play the RustPi boot animation before the desktop.
    pub boot_anim: bool,
    pub sw_cursor: bool,
    pub perf: bool,
    pub perf_panel: bool,
    pub perf_pointer: bool,
    /// `perfapp=NAME:ARG`.
    pub perf_app: Option<&'static str>,
    pub no_latch: bool,
    pub wmlog: bool,
    pub debug_keys: bool,
    /// `gpuanim=off`: window animations on the CPU only.
    pub no_gpu_anim: bool,
}

impl Options {
    pub fn parse<'a>(args: impl Iterator<Item = &'a str>) -> Options {
        let mut o = Options::default();
        for a in args {
            match a.split_once('=') {
                Some(("cursor", "sw")) => o.sw_cursor = true,
                Some(("perfapp", v)) if !v.is_empty() => {
                    o.perf_app = Some(alloc::boxed::Box::leak(
                        alloc::string::String::from(v).into_boxed_str(),
                    ));
                }
                Some(("gpuanim", "off")) => o.no_gpu_anim = true,
                _ => match a {
                    "swcursor" => o.sw_cursor = true,
                    "bootanim" => o.boot_anim = true,
                    "perf" => o.perf = true,
                    "perfpanel" => o.perf_panel = true,
                    "perfpointer" => o.perf_pointer = true,
                    "nolatch" => o.no_latch = true,
                    "wmlog" => o.wmlog = true,
                    "debugkeys" => o.debug_keys = true,
                    _ => {}
                },
            }
        }
        o
    }
}

/// The identity to show: the board's, from its model in the kernel's hardware report (what
/// `uname -a` prints: "Raspberry Pi 3 Model B Rev 1.2", "Banana Pi BPI-M5"), else the one the
/// command line's `wallpaper=` names, else none (vibeOS). The report is read once, at startup.
pub fn identity<'a>(args: impl Iterator<Item = &'a str>) -> Option<vibe_brand::Identity> {
    let hw = vibe_rt::sysinfo::hardware().unwrap_or_default();
    let model = hw.iter().find(|(k, _)| k == "board.model").map(|(_, v)| v.as_str());
    vibe_brand::Identity::detect(model, args)
}

pub use vibe_wm::apps::{Grant, caps};

/// The commands to start with the desktop: `/data/etc/autostart`, one launcher command per
/// line (`#` comments). Only commands of `apps` are taken: each starts as the launcher would
/// start it, with that entry's grants and nothing more.
pub fn autostart(apps: &[AppEntry]) -> Vec<alloc::string::String> {
    let Ok(b) = vibe_rt::fs::read("/data/etc/autostart") else {
        return Vec::new();
    };
    let mut out: Vec<alloc::string::String> = Vec::new();
    for l in core::str::from_utf8(&b).unwrap_or("").lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if apps.iter().any(|a| a.command == l) && !out.iter().any(|o| o == l) {
            out.push(l.into());
        } else {
            println!("compositor: /data/etc/autostart: {:?} is not a launcher command: ignored", l);
        }
    }
    out
}

/// `perfapp=NAME:ARG`: the launch command of the apps-list entry named NAME (its name, any
/// case, or its program's file name) and ARG; `None` (logged) without such an entry.
pub fn perf_app(
    v: &str,
    apps: &[AppEntry],
) -> Option<(alloc::string::String, alloc::string::String)> {
    let (name, arg) = v.split_once(':').unwrap_or((v, ""));
    let program = |a: &AppEntry| {
        a.command
            .split_whitespace()
            .next()
            .and_then(|p| p.rsplit('/').next())
            .map(alloc::string::String::from)
    };
    match apps
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name) || program(a).as_deref() == Some(name))
    {
        Some(a) => Some((a.command.clone(), arg.into())),
        None => {
            println!("compositor: perfapp: no app \"{}\" in {}", name, APPS_CONF);
            None
        }
    }
}

/// Reads the launcher's app list (empty, with a log line, if the file is missing); problems
/// are logged one line each.
pub fn load_apps() -> (Vec<AppEntry>, Vec<Grant>) {
    match vibe_rt::fs::map_static(APPS_CONF) {
        Ok(b) => {
            let a = vibe_wm::apps::parse(core::str::from_utf8(b).unwrap_or(""));
            for p in &a.problems {
                println!("compositor: {}:{}", APPS_CONF, p);
            }
            (a.entries, a.grants)
        }
        Err(e) => {
            println!("compositor: no {}: {:?}", APPS_CONF, e);
            (Vec::new(), Vec::new())
        }
    }
}
