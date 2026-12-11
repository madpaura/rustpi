//! The wallpaper: built-in ones drawn at once, pictures loaded by the host, the cross-fade,
//! fallbacks that are not saved, the slideshow's timer, mode changes.

#![allow(dead_code)]

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_gfx::Surface;
use vibe_proto::{Event, Request, Setting, Settings};
use vibe_wm::*;

const PIC: &str = "/data/wallpapers/beach.png";

fn solid(size: Size, p: u32) -> Surface<'static> {
    let mut s = Surface::new(size.w, size.h);
    s.pixels_mut().fill(p);
    s
}

fn loads(r: &mut Raw) -> Vec<(String, Size)> {
    let out = r
        .actions
        .iter()
        .filter_map(|a| match a {
            HostAction::LoadWallpaper { path, size } => Some((path.clone(), *size)),
            _ => None,
        })
        .collect();
    r.actions.retain(|a| !matches!(a, HostAction::LoadWallpaper { .. }));
    out
}

fn saved(r: &mut Raw) -> Vec<Setting> {
    let out = r
        .actions
        .iter()
        .filter_map(|a| match a {
            HostAction::SettingChanged { setting } => Some(setting.clone()),
            _ => None,
        })
        .collect();
    r.actions.retain(|a| !matches!(a, HostAction::SettingChanged { .. }));
    out
}

fn last_settings(r: &mut Raw, c: ClientId) -> Option<Settings> {
    r.take(c).into_iter().rev().find_map(|e| match e {
        Event::Settings { settings } | Event::FullSettings { settings } => Some(settings),
        _ => None,
    })
}

/// A pixel of the desktop where nothing else is drawn (top-left, above the panel).
fn desktop_px(r: &Raw) -> u32 {
    r.fb.pixel(3, 3).unwrap()
}

fn raw() -> Raw {
    let mut r = Raw::with(Config { screen: Size::new(320, 200), ..Config::default() });
    r.wait(100);
    r.actions.clear();
    r
}

#[test]
fn builtin_wallpapers_switch_with_a_fade() {
    let mut r = raw();
    let c = r.client();
    r.req(c, Request::GetSettings);
    r.take(c);
    let lagoon = desktop_px(&r);
    assert!(r.eng.change_setting(Setting::Wallpaper("rustpi".into())));
    r.drain();
    assert_eq!(saved(&mut r), vec![Setting::Wallpaper("rustpi".into())]);
    assert_eq!(last_settings(&mut r, c).map(|s| s.wallpaper), Some("rustpi".into()));
    // Halfway through the fade: between the two.
    r.wait(200);
    let mid = desktop_px(&r);
    r.wait(400);
    let rustpi = desktop_px(&r);
    assert_ne!(lagoon, rustpi);
    assert!(mid != lagoon && mid != rustpi, "{lagoon:08x} {mid:08x} {rustpi:08x}");
    assert!(!r.eng.wants_frame(), "the fade ends");
    // The same again: accepted, nothing to save; an invalid name: refused.
    assert!(r.eng.change_setting(Setting::Wallpaper("rustpi".into())));
    assert!(!r.eng.change_setting(Setting::Wallpaper("/etc/beach.png".into())));
    assert!(!r.eng.change_setting(Setting::WallpaperMinutes(1441)));
    r.drain();
    assert!(saved(&mut r).is_empty());
    assert!(loads(&mut r).is_empty());
}

#[test]
fn pictures_are_loaded_by_the_host() {
    let mut r = raw();
    let before = desktop_px(&r);
    assert!(r.eng.change_setting(Setting::Wallpaper(PIC.into())));
    r.drain();
    assert_eq!(loads(&mut r), vec![(PIC.into(), Size::new(320, 200))]);
    // Nothing changes until the picture arrives.
    r.wait(100);
    assert_eq!(desktop_px(&r), before);
    // A stale answer (another picture, another size) is ignored.
    assert!(!r.eng.wallpaper_loaded(r.now, "/data/wallpapers/other.png", Size::new(320, 200), Some(solid(Size::new(320, 200), 0xff112233))));
    assert!(!r.eng.wallpaper_loaded(r.now, PIC, Size::new(640, 400), Some(solid(Size::new(640, 400), 0xff112233))));
    assert!(r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), Some(solid(Size::new(320, 200), 0xff112233))));
    r.wait(600);
    assert_eq!(desktop_px(&r), 0xff112233);
    assert_eq!(r.eng.settings().wallpaper, PIC);
}

#[test]
fn an_unreadable_picture_gives_way_to_the_default_without_saving() {
    let mut r = Raw::with(Config {
        screen: Size::new(320, 200),
        identity: Some(vibe_brand::Identity::RaspberryPi),
        wallpaper: "rustpi".into(),
        ..Config::default()
    });
    r.wait(100);
    let rustpi = desktop_px(&r);
    r.actions.clear();
    let c = r.client();
    r.req(c, Request::GetSettings);
    r.take(c);
    r.eng.change_setting(Setting::Wallpaper("lagoon".into()));
    r.eng.change_setting(Setting::Wallpaper(PIC.into()));
    r.drain();
    saved(&mut r);
    loads(&mut r);
    r.wait(600);
    assert!(r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), None));
    r.drain();
    r.wait(600);
    // The board's default (RustPi) is shown and reported, nothing is saved.
    assert_eq!(desktop_px(&r), rustpi);
    assert_eq!(last_settings(&mut r, c).map(|s| s.wallpaper), Some("rustpi".into()));
    assert!(saved(&mut r).is_empty());
}

/// The desktop well above the panel (no clock, no shadow): rows 0..120.
fn upper(r: &Raw) -> Vec<u32> {
    (0..120).flat_map(|y| (0..320).map(move |x| (x, y))).map(|(x, y)| r.fb.pixel(x, y).unwrap()).collect()
}

fn banana_raw(wallpaper: &str, dark: bool) -> Raw {
    let mut r = Raw::with(Config {
        screen: Size::new(320, 200),
        identity: Some(vibe_brand::Identity::BananaPi),
        wallpaper: wallpaper.into(),
        dark,
        ..Config::default()
    });
    r.wait(100);
    r
}

#[test]
fn a_banana_pi_falls_back_to_its_own_wallpaper() {
    // An invalid name in the configuration means the board's wallpaper.
    let r = banana_raw("nope", false);
    assert_eq!(r.eng.settings().wallpaper, "banana");
    let banana = upper(&r);
    // An unreadable picture gives way to the banana too, unsaved.
    let mut r = banana_raw("lagoon", false);
    let c = r.client();
    r.req(c, Request::GetSettings);
    r.take(c);
    r.eng.change_setting(Setting::Wallpaper(PIC.into()));
    r.drain();
    saved(&mut r);
    loads(&mut r);
    r.wait(600);
    assert!(r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), None));
    r.drain();
    r.wait(600);
    assert_eq!(last_settings(&mut r, c).map(|s| s.wallpaper), Some("banana".into()));
    assert!(saved(&mut r).is_empty());
    assert_eq!(upper(&r), banana);
    // While a picture loads at startup the plain colour is the banana's dark ground, in
    // either theme.
    let r = banana_raw(PIC, false);
    assert_eq!(r.fb.pixel(160, 100).unwrap() & 0xffffff, vibe_brand::palette::FORGE.0 & 0xffffff);
}

#[test]
fn the_banana_is_a_builtin_like_the_others() {
    let mut r = raw();
    let c = r.client();
    r.req(c, Request::GetSettings);
    r.take(c);
    assert!(r.eng.change_setting(Setting::Wallpaper("rustpi".into())));
    r.drain();
    r.wait(600);
    let rustpi = upper(&r);
    saved(&mut r);
    assert!(r.eng.change_setting(Setting::Wallpaper("banana".into())));
    r.drain();
    assert_eq!(saved(&mut r), vec![Setting::Wallpaper("banana".into())]);
    assert_eq!(last_settings(&mut r, c).map(|s| s.wallpaper), Some("banana".into()));
    assert!(loads(&mut r).is_empty(), "drawn, not loaded");
    r.wait(600);
    let banana = upper(&r);
    assert_ne!(banana, rustpi);
    // One version for both themes: a theme change leaves the desktop's ground as it is.
    assert!(r.eng.change_setting(Setting::Dark(true)));
    r.drain();
    r.wait(600);
    assert_eq!(upper(&r), banana);
    // The slideshow moves to it like to any other.
    r.eng.rotate_wallpaper("lagoon");
    r.eng.rotate_wallpaper("banana");
    assert_eq!(r.eng.settings().wallpaper, "banana");
}

#[test]
fn the_slideshow_asks_for_the_next_one_and_does_not_save() {
    let mut r = raw();
    assert_eq!(r.eng.next_deadline().map(|t| t > r.now + 60_000), Some(false), "only the clock");
    assert!(r.eng.change_setting(Setting::WallpaperMinutes(1)));
    r.drain();
    assert_eq!(saved(&mut r), vec![Setting::WallpaperMinutes(1)]);
    let due = r.now + 60_000;
    assert!(r.eng.next_deadline().is_some_and(|t| t <= due));
    r.wait(59_000);
    assert!(!r.actions.iter().any(|a| matches!(a, HostAction::NextWallpaper { .. })));
    r.wait(1_100);
    let next: Vec<_> = r.actions.iter().filter(|a| matches!(a, HostAction::NextWallpaper { .. })).cloned().collect();
    assert_eq!(next, vec![HostAction::NextWallpaper { current: "lagoon".into() }]);
    r.actions.clear();
    r.eng.rotate_wallpaper(PIC);
    r.drain();
    assert_eq!(loads(&mut r), vec![(PIC.into(), Size::new(320, 200))]);
    assert!(saved(&mut r).is_empty(), "the slideshow's choices are not saved");
    assert_eq!(r.eng.settings().wallpaper, PIC);
    // Off: no more wake-ups for it.
    r.eng.change_setting(Setting::WallpaperMinutes(0));
    r.wait(130_000);
    assert!(!r.actions.iter().any(|a| matches!(a, HostAction::NextWallpaper { .. })));
}

#[test]
fn a_picture_follows_mode_changes_and_starts_on_a_plain_colour() {
    let mut r = Raw::with(Config { screen: Size::new(320, 200), wallpaper: PIC.into(), dark: true, ..Config::default() });
    r.drain();
    assert_eq!(loads(&mut r), vec![(PIC.into(), Size::new(320, 200))]);
    r.wait(50);
    let plain = desktop_px(&r);
    assert_eq!(r.fb.pixel(160, 100).unwrap() & 0xffffff, plain & 0xffffff, "a plain colour meanwhile");
    r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), Some(solid(Size::new(320, 200), 0xff445566)));
    r.wait(600);
    r.eng.resize_screen(Size::new(400, 300));
    r.fb = Surface::new(400, 300);
    r.drain();
    assert_eq!(loads(&mut r), vec![(PIC.into(), Size::new(400, 300))]);
    r.wait(50);
    assert_eq!(desktop_px(&r), 0xff445566, "the old picture, scaled, meanwhile");
}

#[test]
fn reduce_motion_switches_at_once() {
    let mut r = Raw::with(Config { screen: Size::new(320, 200), reduce_motion: true, ..Config::default() });
    r.wait(100);
    r.eng.change_setting(Setting::Wallpaper(PIC.into()));
    r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), Some(solid(Size::new(320, 200), 0xff010203)));
    r.frame();
    assert_eq!(desktop_px(&r), 0xff010203);
    assert!(!r.eng.wants_frame());
}

#[test]
fn a_picture_ready_before_the_first_frame_shows_at_once() {
    // As after the boot animation: loaded before anything was drawn, nothing to fade from.
    let mut r = Raw::with(Config { screen: Size::new(320, 200), wallpaper: PIC.into(), ..Config::default() });
    r.drain();
    assert_eq!(loads(&mut r), vec![(PIC.into(), Size::new(320, 200))]);
    assert!(r.eng.wallpaper_loaded(r.now, PIC, Size::new(320, 200), Some(solid(Size::new(320, 200), 0xff0a0b0c))));
    r.frame();
    assert_eq!(desktop_px(&r), 0xff0a0b0c);
}
