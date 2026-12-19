//! The Bay shell's behaviour: the dock (pinned apps, windows grouped by app, clicks, its
//! right-click menu, pins saved as a setting), the top bar's app and Window menus, and the
//! Control Centre (switches, the volume slider, the network line).

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_proto::{Button, Event, Request, Setting};
use vibe_wm::keymap::evdev::*;
use vibe_wm::*;

fn bay() -> Raw {
    Raw::with(Config {
        window_style: vibe_proto::WINDOW_BAY,
        apps: vec![
            AppEntry::new("Terminal", Icon::Terminal, "/bin/term"),
            AppEntry::new("Files", Icon::Folder, "/bin/files"),
            AppEntry::new("Settings", Icon::Settings, "/bin/settings"),
        ],
        dock_pins: "Files, Terminal, Nowhere".into(),
        ..Config::default()
    })
}

/// A client that says it is `name` (as an app's client does).
fn named(r: &mut Raw, name: &str) -> ClientId {
    let c = r.eng.client_connected().unwrap();
    r.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: name.into(), icon: 0 });
    c
}

fn centre(r: Rect) -> (i32, i32) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

fn click_at(r: &mut Raw, rect: Rect) {
    let (x, y) = centre(rect);
    r.click(x, y);
    r.wait(50);
}

fn right_click(r: &mut Raw, rect: Rect) {
    let (x, y) = centre(rect);
    r.move_to(x, y);
    r.now += 5;
    r.eng.pointer_button(r.now, Button::Right, true);
    r.now += 5;
    r.eng.pointer_button(r.now, Button::Right, false);
    r.drain();
}

fn tile(r: &Raw, name: &str) -> Rect {
    r.eng.dock_tiles().into_iter().find(|t| t.0 == name).unwrap_or_else(|| panic!("no {name} tile")).1
}

fn row(r: &Raw, label: &str) -> Rect {
    let rows = r.eng.popup_rows().expect("a popup is open");
    rows.iter().find(|x| x.0 == label).unwrap_or_else(|| panic!("no {label:?} in {rows:?}")).1
}

fn names(r: &Raw) -> Vec<(String, bool)> {
    r.eng.dock_tiles().into_iter().map(|t| (t.0, t.2)).collect()
}

#[test]
fn the_dock_shows_apps_not_windows() {
    let mut r = bay();
    // Pinned apps (an unknown name skipped), nothing running.
    assert_eq!(names(&r), vec![("Files".into(), false), ("Terminal".into(), false)]);
    // A pinned app without a window starts.
    { let t = tile(&r, "Files"); click_at(&mut r, t); }
    assert!(r.actions.contains(&HostAction::Launch { command: "/bin/files".into() }));
    // Two Files windows share one tile; a client no app matches gets one of its own, after.
    let f = named(&mut r, "Files");
    r.window(f, 1, 300, 200);
    r.window(f, 2, 300, 200);
    let o = named(&mut r, "Other");
    r.window(o, 1, 300, 200);
    r.wait(300);
    assert_eq!(names(&r), vec![("Files".into(), true), ("Terminal".into(), false), ("Other".into(), true)]);
    // Files in front: its tile cycles between its windows.
    { let t = tile(&r, "Files"); click_at(&mut r, t); }
    r.wait(300);
    let first = (r.info(f, 1).focused, r.info(f, 2).focused);
    assert!(first.0 || first.1);
    { let t = tile(&r, "Files"); click_at(&mut r, t); }
    r.wait(300);
    assert_eq!((r.info(f, 1).focused, r.info(f, 2).focused), (first.1, first.0), "cycled");
    // One window in front: the tile minimizes it; again, it comes back.
    { let t = tile(&r, "Other"); click_at(&mut r, t); }
    r.wait(300);
    assert!(r.info(o, 1).focused);
    { let t = tile(&r, "Other"); click_at(&mut r, t); }
    r.wait(400);
    assert!(r.info(o, 1).minimized);
    { let t = tile(&r, "Other"); click_at(&mut r, t); }
    r.wait(400);
    assert!(!r.info(o, 1).minimized && r.info(o, 1).focused);
}

#[test]
fn the_dock_menu_lists_windows_and_pins() {
    let mut r = bay();
    let f = named(&mut r, "Files");
    r.window(f, 1, 300, 200);
    r.wait(300);
    // Right-click: the window, then pin and quit items.
    { let t = tile(&r, "Files"); right_click(&mut r, t); }
    let rows: Vec<String> = r.eng.popup_rows().unwrap().into_iter().map(|x| x.0).collect();
    assert_eq!(rows, vec!["win 1", "Remove from Dock", "Hide", "Quit"]);
    // Unpinning saves the remaining pins; Files stays while it runs.
    let at = row(&r, "Remove from Dock");
    click_at(&mut r, at);
    assert!(r.eng.popup_rows().is_none());
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::DockPins("Terminal".into()) }));
    assert_eq!(names(&r), vec![("Terminal".into(), false), ("Files".into(), true)]);
    // Quit asks every window of the app to close.
    { let t = tile(&r, "Files"); right_click(&mut r, t); }
    let at = row(&r, "Quit");
    r.take(f);
    click_at(&mut r, at);
    assert!(r.take(f).contains(&Event::CloseRequested { window: 1 }));
    // A pin set from the outside takes effect at once.
    assert!(r.eng.change_setting(Setting::DockPins("Settings".into())));
    assert_eq!(names(&r)[0], ("Settings".into(), false));
}

#[test]
fn top_bar_app_and_window_menus() {
    let mut r = bay();
    let f = named(&mut r, "Files");
    r.window(f, 1, 300, 200);
    r.window(f, 2, 300, 200);
    r.wait(300);
    // The app menu is the focused app's.
    { let t = r.eng.top_bar_button("apps"); click_at(&mut r, t); }
    let rows: Vec<String> = r.eng.popup_rows().unwrap().into_iter().map(|x| x.0).collect();
    assert_eq!(rows, vec!["Remove from Dock", "Hide Files", "Hide Others", "Quit Files"]);
    // Its button toggles it.
    { let t = r.eng.top_bar_button("apps"); click_at(&mut r, t); }
    assert!(r.eng.popup_rows().is_none());
    // Window menu: Zoom maximizes the focused window into the work area.
    { let t = r.eng.top_bar_button("window"); click_at(&mut r, t); }
    let at = row(&r, "Zoom");
    click_at(&mut r, at);
    r.wait(400);
    assert_eq!(r.info(f, 2).mode, Mode::Maximized);
    assert_eq!(r.info(f, 2).frame.y, r.eng.work_area().y);
    // It lists the app's windows; choosing one focuses it.
    { let t = r.eng.top_bar_button("window"); click_at(&mut r, t); }
    assert!(r.eng.popup_rows().unwrap().iter().any(|x| x.0 == "Restore"));
    let rows = r.eng.popup_rows().unwrap();
    let other = rows.iter().find(|x| x.0 == "win 1").unwrap().1;
    click_at(&mut r, other);
    r.wait(300);
    assert!(r.info(f, 1).focused);
    // Hide Files minimizes both.
    { let t = r.eng.top_bar_button("apps"); click_at(&mut r, t); }
    let at = row(&r, "Hide Files");
    click_at(&mut r, at);
    r.wait(400);
    assert!(r.info(f, 1).minimized && r.info(f, 2).minimized);
    // With nothing focused the app menu is the system's.
    { let t = r.eng.top_bar_button("apps"); click_at(&mut r, t); }
    assert_eq!(r.eng.popup_rows().unwrap().into_iter().map(|x| x.0).collect::<Vec<_>>(), vec!["System Settings…"]);
    r.tap(KEY_ESC);
    assert!(r.eng.popup_rows().is_none());
}

#[test]
fn control_centre() {
    let mut r = bay();
    r.eng.set_network(NetStatus { present: true, up: true, wireless: true, addr: Some([192, 168, 1, 5]), ..NetStatus::default() });
    { let t = r.eng.top_bar_button("control"); click_at(&mut r, t); }
    assert!(r.eng.popup_rows().is_some());
    // A switch: dark appearance, the menu stays open.
    assert!(!r.eng.dark());
    let at = row(&r, "Dark appearance");
    click_at(&mut r, at);
    assert!(r.eng.dark());
    assert!(r.eng.popup_rows().is_some());
    // The slider: a quarter of the way along is about 25 %.
    let s = row(&r, "slider");
    r.actions.clear();
    let x = s.x + 40 + (s.w - 54) / 4;
    r.click(x, s.y + s.h / 2);
    let v = r.eng.settings().volume;
    assert!((20..=30).contains(&v), "volume {v}");
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::Volume(v) }));
    // The network line follows the network, also while open.
    assert!(r.eng.popup_rows().unwrap().iter().any(|x| x.0 == "Network"));
    r.eng.set_network(NetStatus { present: true, up: false, wireless: true, addr: None, ..NetStatus::default() });
    assert!(r.eng.popup_rows().is_some());
    // System Settings… starts Settings and closes the menu.
    let at = row(&r, "System Settings…");
    click_at(&mut r, at);
    assert!(r.actions.contains(&HostAction::Launch { command: "/bin/settings".into() }));
    assert!(r.eng.popup_rows().is_none());
    // Window style: back to Lagoon, which has no top bar.
    { let t = r.eng.top_bar_button("control"); click_at(&mut r, t); }
    let at = row(&r, "Window style");
    click_at(&mut r, at);
    assert_eq!(r.eng.window_style(), vibe_proto::WINDOW_LAGOON);
    assert_eq!(r.eng.top_bar_button("control"), Rect::EMPTY);
}

#[test]
fn network_icons_and_menus() {
    let mut r = bay();
    let names = |r: &Raw| -> Vec<String> { r.eng.popup_rows().unwrap().into_iter().map(|x| x.0).collect() };
    // No device: no icons; the layout chip sits next to the speaker.
    assert_eq!(r.eng.top_bar_button("wifi"), Rect::EMPTY);
    assert_eq!(r.eng.top_bar_button("wired"), Rect::EMPTY);
    // Both devices: WiFi next to the speaker, wired left of it.
    let wifi = |on, connected| vibe_wm::WifiState { on, connected, joining: false, ssid: "Home".into(), rssi: -50 };
    r.eng.set_network(NetStatus {
        present: true,
        up: true,
        wireless: true,
        addr: Some([192, 168, 1, 5]),
        wired: Some(false),
        wifi: Some(wifi(true, true)),
    });
    r.wait(50);
    let (w, e, s) = (r.eng.top_bar_button("wifi"), r.eng.top_bar_button("wired"), r.eng.top_bar_button("sound"));
    assert!(!w.is_empty() && !e.is_empty());
    assert!(e.right() <= w.x && w.right() <= s.x, "wired {e:?} wifi {w:?} sound {s:?}");
    // The WiFi menu: the switch, the network, its address, the settings.
    click_at(&mut r, w);
    assert_eq!(names(&r), vec!["Wi-Fi", "Connected", "Home", "Address", "Wi-Fi Settings…"]);
    // Switching off: asked of the host, shown at once, the menu stays.
    r.actions.clear();
    let at = row(&r, "Wi-Fi");
    click_at(&mut r, at);
    assert!(r.actions.contains(&HostAction::WifiPower { on: false }));
    assert_eq!(names(&r), vec!["Wi-Fi", "Wi-Fi is off", "Wi-Fi Settings…"]);
    // The kernel confirms; then on again.
    r.eng.set_network(NetStatus { present: true, up: false, wireless: true, addr: None, wired: Some(false), wifi: Some(wifi(false, false)) });
    let at = row(&r, "Wi-Fi");
    r.actions.clear();
    click_at(&mut r, at);
    assert!(r.actions.contains(&HostAction::WifiPower { on: true }));
    assert_eq!(names(&r), vec!["Wi-Fi", "Not connected", "Wi-Fi Settings…"]);
    r.tap(KEY_ESC);
    // The wired icon's menu follows the cable.
    let e = r.eng.top_bar_button("wired");
    click_at(&mut r, e);
    assert_eq!(names(&r), vec!["Ethernet", "Cable unplugged", "Network Settings…"]);
    r.eng.set_network(NetStatus {
        present: true,
        up: true,
        wireless: false,
        addr: Some([10, 0, 0, 7]),
        wired: Some(true),
        wifi: Some(wifi(true, false)),
    });
    assert_eq!(names(&r), vec!["Ethernet", "Connected", "Address", "Network Settings…"]);
    // Its own icon closes it.
    let e = r.eng.top_bar_button("wired");
    click_at(&mut r, e);
    assert!(r.eng.popup_rows().is_none());
    // The WiFi radio goes away (a USB adapter unplugged): its icon too.
    r.eng.set_network(NetStatus { present: true, up: true, wireless: false, addr: Some([10, 0, 0, 7]), wired: Some(true), wifi: None });
    assert_eq!(r.eng.top_bar_button("wifi"), Rect::EMPTY);
    assert!(!r.eng.top_bar_button("wired").is_empty());
    // Its settings item: Settings at the Network page (its entry's command and grants).
    let e = r.eng.top_bar_button("wired");
    click_at(&mut r, e);
    r.actions.clear();
    let at = row(&r, "Network Settings…");
    click_at(&mut r, at);
    assert!(r.actions.contains(&HostAction::LaunchWith {
        command: "/bin/settings".into(),
        args: vec!["--page".into(), "3".into()],
    }));
    assert!(r.eng.popup_rows().is_none());
}

#[test]
fn sound_menu_and_outputs() {
    let mut r = bay();
    // The speaker opens the Sound menu, not the Control Centre.
    { let t = r.eng.top_bar_button("sound"); click_at(&mut r, t); }
    let rows: Vec<String> = r.eng.popup_rows().unwrap().into_iter().map(|x| x.0).collect();
    assert_eq!(rows, vec!["Sound  100 %", "slider", "Output", "Automatic", "Headphone jack", "HDMI", "Bluetooth", "Remote desktop", "Sound Settings…"]);
    // Choosing an output applies and saves it; the menu stays open, its check moves.
    let at = row(&r, "HDMI");
    click_at(&mut r, at);
    assert_eq!(r.eng.settings().sound_output, vibe_proto::SOUND_HDMI);
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::SoundOutput(vibe_proto::SOUND_HDMI) }));
    assert!(r.eng.popup_rows().is_some());
    // The speaker toggles it shut.
    { let t = r.eng.top_bar_button("sound"); click_at(&mut r, t); }
    assert!(r.eng.popup_rows().is_none());
    // The Control Centre's Output row cycles: HDMI -> Bluetooth -> Remote desktop -> Automatic.
    { let t = r.eng.top_bar_button("control"); click_at(&mut r, t); }
    let at = row(&r, "Output");
    click_at(&mut r, at);
    assert_eq!(r.eng.settings().sound_output, vibe_proto::SOUND_BLUETOOTH);
    let at = row(&r, "Output");
    click_at(&mut r, at);
    assert_eq!(r.eng.settings().sound_output, vibe_proto::SOUND_REMOTE);
    let at = row(&r, "Output");
    click_at(&mut r, at);
    assert_eq!(r.eng.settings().sound_output, vibe_proto::SOUND_AUTO);
}

#[test]
fn middle_click_opens_another_window() {
    let mut r = bay();
    let f = named(&mut r, "Files");
    r.window(f, 1, 300, 200);
    r.wait(300);
    r.actions.clear();
    let (x, y) = centre(tile(&r, "Files"));
    r.move_to(x, y);
    r.now += 5;
    r.eng.pointer_button(r.now, Button::Middle, true);
    r.now += 5;
    r.eng.pointer_button(r.now, Button::Middle, false);
    r.drain();
    // Running already: a new one is started anyway (a plain click would only focus it).
    assert_eq!(r.actions, vec![HostAction::Launch { command: "/bin/files".into() }]);
    assert!(r.eng.popup_rows().is_none());
}
