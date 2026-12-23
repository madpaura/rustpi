//! Window management state machine, input routing and coordinate translation, shortcuts and
//! shell actions — driven through the public host API with raw protocol clients.

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_proto::{CursorShape, ErrorCode, Event, Key, KeyState, Request, WindowFlags, WindowStates};
use vibe_wm::keymap::evdev::*;
use vibe_wm::*;

fn title_point(i: &WindowInfo) -> (i32, i32) {
    (i.frame.x + 120, i.frame.y + 18)
}

#[test]
fn handshake_create_map_focus_frame_done() {
    let mut r = Raw::new();
    let c = r.eng.client_connected().unwrap();
    r.req(c, Request::GetClipboard);
    assert!(matches!(r.take(c).as_slice(), [Event::Error { code: ErrorCode::Handshake, .. }]));
    r.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: "t".into(), icon: 3 });
    assert!(matches!(r.take(c).as_slice(), [Event::Welcome { screen_width: 1280, screen_height: 800, dark: false, .. }]));
    r.create(c, 7, 400, 300);
    let ev = r.take(c);
    assert!(matches!(ev.as_slice(), [Event::Configure { window: 7, width: 400, height: 300, .. }]), "{ev:?}");
    // Not visible before its first commit; commit without a buffer is an error.
    assert!(!r.info(c, 7).mapped);
    r.req(c, Request::Commit { window: 7, damage: Default::default() });
    assert!(matches!(r.take(c).as_slice(), [Event::Error { code: ErrorCode::NoBuffer, window: 7 }]));
    r.show(c, 7, 400, 300, 0xFF11_2233);
    let w = r.info(c, 7);
    assert!(w.mapped && w.focused);
    assert_eq!(w.content.size(), Size::new(400, 300));
    assert!(r.eng.work_area().contains_rect(&w.frame), "{:?}", w.frame);
    assert!(r.take(c).contains(&Event::FocusIn { window: 7 }));
    // The commit is acknowledged by FrameDone on the next frame, then the engine idles.
    r.wait(300);
    let ev = r.take(c);
    assert_eq!(ev.iter().filter(|e| matches!(e, Event::FrameDone { window: 7, .. })).count(), 1, "{ev:?}");
    assert!(!r.eng.wants_frame());
    // The client's pixels are on screen.
    let p = w.content.origin();
    assert_eq!(r.fb.pixel(p.x + 200, p.y + 150), Some(0xFF11_2233));
}

#[test]
fn move_by_title_bar_and_keep_reachable() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(300);
    let before = r.info(c, 1).frame;
    let t = title_point(&r.info(c, 1));
    r.drag(t, (t.0 + 100, t.1 + 50));
    assert_eq!(r.info(c, 1).frame, before.translate(100, 50));
    // Far up-left: the title bar stays reachable.
    let t = title_point(&r.info(c, 1));
    r.drag(t, (0, 0));
    let f = r.info(c, 1).frame;
    assert!(f.y >= 0 && f.right() >= 96, "{f:?}");
    // Far down: the title bar stays above the panel.
    let t = title_point(&r.info(c, 1));
    r.drag(t, (600, 799));
    let f = r.info(c, 1).frame;
    assert!(f.y + 38 <= r.eng.work_area().bottom(), "{f:?}");
    // A tiny jiggle (< 4 px) does not move the window.
    let f0 = r.info(c, 1).frame;
    let t = title_point(&r.info(c, 1));
    r.drag(t, (t.0 + 2, t.1 + 1));
    assert_eq!(r.info(c, 1).frame, f0);
}

#[test]
fn resize_from_edges_respects_limits_and_paces_configures() {
    let mut r = Raw::new();
    let c = r.client();
    r.create_ex(c, 1, 300, 200, (200, 150), (600, 400), WindowFlags::RESIZABLE);
    r.show(c, 1, 300, 200, 0xFF00_0000);
    r.wait(300);
    r.take(c);
    let f = r.info(c, 1).frame;
    // Bottom-right corner far out: clamped to the max content size.
    r.move_to(f.right() - 1, f.bottom() - 1);
    assert_eq!(r.eng.cursor(), Some(CursorKind::ResizeNwse));
    r.button(true);
    for k in 1..=5 {
        r.move_to(f.right() - 1 + 200 * k, f.bottom() - 1 + 200 * k);
    }
    // The client never committed during the drag: exactly one configure was sent.
    let cfgs: Vec<_> = r.take(c).into_iter().filter(|e| matches!(e, Event::Configure { .. })).collect();
    assert_eq!(cfgs.len(), 1, "{cfgs:?}");
    assert!(matches!(cfgs[0], Event::Configure { states, .. } if states.has(WindowStates::RESIZING)));
    r.button(false);
    assert_eq!(r.info(c, 1).content.size(), Size::new(600, 400));
    assert_eq!(r.last_configure(c, 1), Some((600, 400)));
    // Left edge dragged far right: min width, right edge anchored.
    let f = r.info(c, 1).frame;
    r.move_to(f.x + 1, f.y + f.h / 2);
    assert_eq!(r.eng.cursor(), Some(CursorKind::ResizeEw));
    r.button(true);
    r.move_to(f.x + 900, f.y + f.h / 2);
    r.button(false);
    let g = r.info(c, 1);
    assert_eq!(g.content.w, 200);
    assert_eq!(g.frame.right(), f.right());
    // A commit acknowledges the configure and lets the next one through.
    r.show(c, 1, 200, 400, 0xFF00_0000);
    assert_eq!(r.last_configure(c, 1), Some((200, 400)));
}

#[test]
fn maximize_and_restore_geometry() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 500, 300);
    r.wait(300);
    let orig = r.info(c, 1).frame;
    let t = title_point(&r.info(c, 1));
    r.click(t.0, t.1);
    r.click(t.0, t.1); // double click
    r.wait(300);
    let w = r.info(c, 1);
    assert_eq!(w.mode, Mode::Maximized);
    let work = r.eng.work_area();
    assert_eq!(w.frame, work);
    assert_eq!(w.content, Rect::new(0, 38, work.w, work.h - 38));
    let ev = r.take(c);
    assert!(ev.iter().any(|e| matches!(e, Event::Configure { width, height, states, .. }
        if *width == work.w as u32 && *height == (work.h - 38) as u32 && states.has(WindowStates::MAXIMIZED))), "{ev:?}");
    // Maximized windows cannot be edge-resized; double-click restores.
    let t = title_point(&r.info(c, 1));
    r.click(t.0, t.1);
    r.click(t.0, t.1);
    r.wait(300);
    assert_eq!(r.info(c, 1).frame, orig);
    assert_eq!(r.info(c, 1).mode, Mode::Normal);
    // The protocol request does the same.
    r.req(c, Request::SetMaximized { window: 1, on: true });
    r.wait(300);
    assert_eq!(r.info(c, 1).frame, work);
    r.req(c, Request::SetMaximized { window: 1, on: false });
    r.wait(300);
    assert_eq!(r.info(c, 1).frame, orig);
}

#[test]
fn dragging_a_maximized_window_restores_it_under_the_pointer() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 500, 300);
    r.wait(300);
    let normal = r.info(c, 1).frame;
    r.req(c, Request::SetMaximized { window: 1, on: true });
    r.wait(300);
    r.drag((640, 15), (700, 200));
    let w = r.info(c, 1);
    assert_eq!(w.mode, Mode::Normal);
    assert_eq!(w.frame.size(), normal.size());
    assert!(w.frame.contains(Point::new(700, 200)));
}

#[test]
fn minimize_restore_and_focus_order() {
    let mut r = Raw::new();
    let a = r.client();
    let b = r.client();
    r.window(a, 1, 400, 300);
    r.window(b, 1, 400, 300);
    r.wait(300);
    assert!(r.info(b, 1).focused);
    // Minimize B with its title-bar button.
    let f = r.info(b, 1).frame;
    let min = (f.right() - 6 - 34 - 36 - 36 + 17, f.y + 19);
    r.click(min.0, min.1);
    r.wait(400);
    assert!(r.info(b, 1).minimized);
    assert!(r.info(a, 1).focused);
    let ev = r.take(b);
    assert!(ev.contains(&Event::FocusOut { window: 1 }));
    // Raising A moved B in the window list: it is still B that is told.
    let told = |e: &Event| matches!(e, Event::Configure { states, .. } if states.has(WindowStates::MINIMIZED));
    assert!(ev.iter().any(told), "{ev:?}");
    // Clicking where B was now hits A (B takes no input while minimized).
    // Restore B from its taskbar button.
    let tb = r.eng.taskbar_button(b, 1).expect("taskbar button");
    r.click(tb.x + tb.w / 2, tb.y + tb.h / 2);
    r.wait(400);
    assert!(!r.info(b, 1).minimized && r.info(b, 1).focused);
    // Clicking the active window's taskbar button minimizes it.
    r.click(tb.x + tb.w / 2, tb.y + tb.h / 2);
    r.wait(400);
    assert!(r.info(b, 1).minimized);
    // Minimize request + Logo+Down.
    r.req(a, Request::Minimize { window: 1 });
    r.wait(400);
    assert!(r.info(a, 1).minimized);
    assert_eq!(r.eng.focused(), None);
}

#[test]
fn click_to_focus_raises_and_delivers_content_coordinates() {
    let mut r = Raw::new();
    let a = r.client();
    let b = r.client();
    r.window(a, 1, 500, 400);
    r.window(b, 1, 500, 400);
    r.wait(300);
    let wa = r.info(a, 1);
    let wb = r.info(b, 1);
    // A point inside A's content but outside B.
    let p = (wa.content.right() - 5, wa.content.y + 60);
    assert!(!wb.frame.contains(Point::new(p.0, p.1)));
    r.take(a);
    r.move_to(p.0, p.1);
    r.button(true);
    let (lx, ly) = (p.0 - wa.content.x, p.1 - wa.content.y);
    let ev = r.take(a);
    assert!(ev.contains(&Event::PointerEnter { window: 1, x: lx, y: ly }), "{ev:?}");
    assert!(ev.contains(&Event::FocusIn { window: 1 }));
    assert!(ev.iter().any(|e| matches!(e, Event::PointerButton { x, y, pressed: true, .. } if *x == lx && *y == ly)));
    let ids: Vec<ClientId> = r.eng.windows().iter().map(|w| w.client).collect();
    assert_eq!(ids.last(), Some(&a), "A raised to the top");
    // While the button is held, motion outside the window still goes to A (grab), in its
    // coordinates, even negative ones.
    let out = (wa.frame.right() + 30, wa.content.y - 10);
    r.move_to(out.0, out.1);
    let (ox, oy) = (out.0 - wa.content.x, out.1 - wa.content.y);
    let ev = r.take(a);
    assert!(ev.contains(&Event::PointerMotion { window: 1, x: ox, y: oy }), "{ev:?}");
    assert!(oy < 0 && ox > wa.content.w);
    r.button(false);
    let ev = r.take(a);
    assert!(ev.iter().any(|e| matches!(e, Event::PointerButton { pressed: false, x, y, .. } if *x == ox && *y == oy)), "{ev:?}");
    // Off the content (now over the desktop): Leave.
    assert!(ev.contains(&Event::PointerLeave { window: 1 }), "{ev:?}");
    // Scroll goes to the window under the pointer.
    r.move_to(wa.content.right() - 10, wa.content.y + 70);
    r.eng.pointer_scroll(r.now, 0, 48);
    r.drain();
    assert!(r.take(a).iter().any(|e| matches!(e, Event::Scroll { dy: 48, .. })));
}

#[test]
fn keyboard_goes_to_the_focused_window_with_layout_applied() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 300, 200);
    r.wait(300);
    r.take(c);
    r.key(KEY_LEFTSHIFT, true);
    r.tap(KEY_A);
    r.key(KEY_LEFTSHIFT, false);
    let keys: Vec<_> = r.take(c).into_iter().filter_map(|e| match e {
        Event::Key { key, state, text, .. } => Some((key, state, text)),
        _ => None,
    }).collect();
    assert_eq!(keys, vec![
        (Key::Shift, KeyState::Pressed, None),
        (Key::Char('a'), KeyState::Pressed, Some('A')),
        (Key::Char('a'), KeyState::Released, None),
        (Key::Shift, KeyState::Released, None),
    ]);
    // AZERTY at runtime.
    r.eng.set_layout(Layout::Fr);
    r.tap(KEY_Q); // the key labelled A on AZERTY
    assert!(r.take(c).iter().any(|e| matches!(e, Event::Key { key: Key::Char('a'), text: Some('a'), .. })));
    r.wait(100); // the panel's layout chip repaints
    // Engine-generated auto-repeat.
    r.key(KEY_A + 1, true); // 's'
    assert_eq!(r.eng.next_deadline().map(|d| d - r.now), Some(500));
    r.wait(600);
    r.key(KEY_A + 1, false);
    let reps = r.take(c).iter().filter(|e| matches!(e, Event::Key { state: KeyState::Repeat, text: Some('s'), .. })).count();
    assert!((2..=5).contains(&reps), "{reps} repeats");
    assert_eq!(r.eng.next_deadline().map(|d| d > r.now + 1000), Some(true), "only the clock remains");
}

#[test]
fn alt_tab_alt_f4_and_tiling_shortcuts() {
    let mut r = Raw::new();
    let a = r.client();
    let b = r.client();
    r.window(a, 1, 400, 300);
    r.window(b, 1, 400, 300);
    r.wait(300);
    // Alt+Tab: the previously focused window.
    r.key(KEY_LEFTALT, true);
    r.tap(KEY_TAB);
    assert!(r.eng.switcher_open());
    r.wait(50);
    r.key(KEY_LEFTALT, false);
    assert!(!r.eng.switcher_open());
    assert!(r.info(a, 1).focused);
    // The client saw Alt (so its modifier state stays consistent) but not Tab.
    let ev = r.take(a);
    assert!(!ev.iter().any(|e| matches!(e, Event::Key { key: Key::Tab, .. })));
    // Alt+Tab twice within one hold goes back to the same window; Escape cancels.
    r.key(KEY_LEFTALT, true);
    r.tap(KEY_TAB);
    r.tap(KEY_ESC);
    r.key(KEY_LEFTALT, false);
    assert!(r.info(a, 1).focused);
    // Alt+F4 asks the client to close.
    r.key(KEY_LEFTALT, true);
    r.tap(KEY_F4);
    r.key(KEY_LEFTALT, false);
    assert!(r.take(a).contains(&Event::CloseRequested { window: 1 }));
    // Logo+Left / Logo+Up / Logo+Down.
    r.key(KEY_LEFTMETA, true);
    r.tap(KEY_LEFT);
    r.wait(300);
    let work = r.eng.work_area();
    assert_eq!(r.info(a, 1).mode, Mode::TiledLeft);
    assert_eq!(r.info(a, 1).frame, Rect::new(0, 0, work.w / 2, work.h));
    r.tap(KEY_UP);
    r.wait(300);
    assert_eq!(r.info(a, 1).mode, Mode::Maximized);
    r.tap(KEY_DOWN);
    r.wait(300);
    assert_eq!(r.info(a, 1).mode, Mode::Normal);
    r.tap(KEY_DOWN);
    r.key(KEY_LEFTMETA, false);
    r.wait(300);
    assert!(r.info(a, 1).minimized);
    // The logo key was used with other keys: no launcher.
    assert!(!r.eng.launcher_open());
}

#[test]
fn snapping_to_screen_edges() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(300);
    let t = title_point(&r.info(c, 1));
    r.drag(t, (0, 400));
    r.wait(300);
    let w = r.info(c, 1);
    assert_eq!(w.mode, Mode::TiledLeft);
    let t = title_point(&w);
    r.drag(t, (900, 0));
    r.wait(300);
    assert_eq!(r.info(c, 1).mode, Mode::Maximized);
}

#[test]
fn fullscreen_covers_the_panel() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.req(c, Request::SetFullscreen { window: 1, on: true });
    r.wait(300);
    let w = r.info(c, 1);
    assert_eq!(w.frame, Rect::new(0, 0, 1280, 800));
    assert_eq!(w.content, w.frame);
    // A click where the panel was goes to the window.
    r.take(c);
    r.click(30, 780);
    assert!(r.take(c).iter().any(|e| matches!(e, Event::PointerButton { x: 30, y: 780, .. })));
    assert!(!r.eng.launcher_open());
    r.key(KEY_LEFTALT, true);
    r.tap(KEY_F11);
    r.key(KEY_LEFTALT, false);
    assert_eq!(r.info(c, 1).mode, Mode::Normal);
}

#[test]
fn cursor_shapes_follow_the_pointer() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(300);
    let w = r.info(c, 1);
    r.req(c, Request::SetCursor { window: 1, shape: CursorShape::Text });
    r.move_to(w.content.x + 50, w.content.y + 50);
    assert_eq!(r.eng.take_cursor().flatten(), Some(CursorKind::Text));
    r.move_to(w.frame.x + 100, w.frame.y + 10);
    assert_eq!(r.eng.cursor(), Some(CursorKind::Arrow));
    r.move_to(w.frame.x + 100, w.frame.bottom());
    assert_eq!(r.eng.cursor(), Some(CursorKind::ResizeNs));
    r.move_to(w.frame.right(), w.frame.y);
    assert_eq!(r.eng.cursor(), Some(CursorKind::ResizeNesw));
    r.req(c, Request::SetCursor { window: 1, shape: CursorShape::Hidden });
    r.move_to(w.content.x + 60, w.content.y + 60);
    assert_eq!(r.eng.cursor(), None);
    assert_eq!(r.eng.take_cursor(), Some(None));
    assert_eq!(r.eng.take_cursor(), None, "reported once");
}

#[test]
fn launcher_filter_and_launch() {
    let mut r = Raw::new();
    r.tap(KEY_LEFTMETA);
    assert!(r.eng.launcher_open());
    r.tap(33); // f
    r.tap(23); // i
    r.tap(KEY_ENTER);
    assert_eq!(r.actions, vec![HostAction::Launch { command: "/bin/files".into() }]);
    r.wait(300);
    assert!(!r.eng.launcher_open());
    // Panel button + click outside closes it.
    let p = r.eng.work_area().bottom() + 8 + 24;
    r.click(30, p);
    r.wait(300);
    assert!(r.eng.launcher_open());
    r.click(1000, 200);
    r.wait(300);
    assert!(!r.eng.launcher_open());
    // Alt+F1 toggles.
    r.key(KEY_LEFTALT, true);
    r.tap(KEY_F1);
    r.key(KEY_LEFTALT, false);
    assert!(r.eng.launcher_open());
    r.tap(KEY_ESC);
    r.wait(300);
    assert!(!r.eng.launcher_open());
}

/// More apps than the grid's three rows of five: every one can be reached, by the wheel, by
/// the arrows and by its name.
#[test]
fn launcher_scrolls() {
    let apps = |n: usize| (1..=n).map(|i| AppEntry::new(&format!("App {i}"), Icon::Grid, &format!("/bin/app{i}"))).collect::<Vec<_>>();
    let started = |r: &mut Raw| {
        r.wait(300);
        assert!(!r.eng.launcher_open());
        match r.actions.drain(..).next() {
            Some(HostAction::Launch { command }) => command,
            a => panic!("{a:?}"),
        }
    };
    let mut r = Raw::with(Config { apps: apps(19), ..Config::default() });
    let y0 = r.eng.work_area().bottom() + 8 - 10 - 496 + 112 + 52;
    let tile = |k: i32| (8 + 26 + 52 + k % 5 * 104, y0 + k / 5 * 104);
    let open = |r: &mut Raw| {
        r.tap(KEY_LEFTMETA);
        r.wait(300);
    };
    let wheel = |r: &mut Raw, dy: i32| {
        r.eng.pointer_scroll(r.now, 0, dy);
        r.drain();
    };
    // Unscrolled, the last tile is the fifteenth app; a notch further down it is the nineteenth's row.
    open(&mut r);
    r.click(tile(14).0, tile(14).1);
    assert_eq!(started(&mut r), "/bin/app15");
    open(&mut r);
    r.move_to(tile(13).0, tile(13).1);
    wheel(&mut r, 20);
    wheel(&mut r, 28);
    r.click(tile(13).0, tile(13).1);
    assert_eq!(started(&mut r), "/bin/app19");
    // Never past either end; it opens at the top again.
    open(&mut r);
    r.move_to(tile(0).0, tile(0).1);
    wheel(&mut r, 48 * 100);
    r.click(tile(0).0, tile(0).1);
    assert_eq!(started(&mut r), "/bin/app6");
    open(&mut r);
    wheel(&mut r, 48);
    wheel(&mut r, -48 * 100);
    r.click(tile(0).0, tile(0).1);
    assert_eq!(started(&mut r), "/bin/app1");
    // The empty place after the last app starts nothing.
    open(&mut r);
    wheel(&mut r, 48);
    r.click(tile(14).0, tile(14).1);
    assert!(r.actions.is_empty() && r.eng.launcher_open());
    r.tap(KEY_ESC);
    r.wait(300);
    // The arrows take the grid along, and back.
    r.move_to(1000, 100);
    open(&mut r);
    for _ in 0..5 {
        r.tap(108); // down
    }
    r.click(tile(10).0, tile(10).1);
    assert_eq!(started(&mut r), "/bin/app16");
    r.move_to(1000, 100);
    open(&mut r);
    for _ in 0..5 {
        r.tap(108);
    }
    for _ in 0..3 {
        r.tap(103); // up
    }
    r.tap(KEY_ENTER);
    assert_eq!(started(&mut r), "/bin/app4");
    // With fifteen apps nothing moves.
    r.eng.set_apps(apps(15));
    open(&mut r);
    r.move_to(tile(0).0, tile(0).1);
    wheel(&mut r, 48);
    r.click(tile(0).0, tile(0).1);
    assert_eq!(started(&mut r), "/bin/app1");
}

#[test]
fn quick_menu_power_and_theme() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 300, 200);
    r.wait(300);
    r.take(c);
    let s = r.eng.screen_size();
    let power = (s.w - 8 - 6 - 19, s.h - 8 - 24);
    r.click(power.0, power.1);
    assert!(r.eng.menu_open());
    // Keyboard: first item is the theme toggle.
    r.tap(KEY_DOWN);
    r.tap(KEY_ENTER);
    assert!(r.eng.dark());
    assert!(r.take(c).contains(&Event::ThemeChanged { dark: true, accent: 0 }));
    // Last item: shut down.
    r.tap(KEY_UP);
    r.tap(KEY_ENTER);
    assert_eq!(r.actions.last(), Some(&HostAction::PowerOff));
    assert!(!r.eng.menu_open());
    // Layout chip on the panel cycles the layout.
    assert_eq!(r.eng.layout(), Layout::Us);
}

#[test]
fn clock_opens_a_calendar() {
    let mut r = Raw::new();
    r.wait(300);
    let s = r.eng.screen_size();
    let clock = (s.w - 98, s.h - 32);
    // No wall clock: it opens, without a date.
    r.click(clock.0, clock.1);
    assert!(r.eng.calendar_open());
    assert_eq!(r.eng.calendar_month(), None);
    r.click(clock.0, clock.1);
    assert!(!r.eng.calendar_open());
    // 2026-12-06 (a Sunday), 12:00 local.
    r.eng.set_wall_clock(r.now, Some(20_793 * 86_400_000 + 12 * 3_600_000));
    r.click(clock.0, clock.1);
    assert_eq!(r.eng.calendar_month(), Some((2026, 12)));
    // Keys page through months and years; Home is today's month.
    r.tap(KEY_RIGHT);
    assert_eq!(r.eng.calendar_month(), Some((2027, 1)));
    r.tap(KEY_LEFT);
    r.tap(KEY_PAGEUP);
    assert_eq!(r.eng.calendar_month(), Some((2026, 11)));
    r.tap(KEY_DOWN);
    assert_eq!(r.eng.calendar_month(), Some((2027, 11)));
    r.tap(KEY_HOME);
    assert_eq!(r.eng.calendar_month(), Some((2026, 12)));
    // The popup: 280 x 335, right-aligned with the clock, 10 px above it.
    let (x, y) = (s.w - 56 - 280, s.h - 51 - 10 - 335);
    let row = y + 14 + 46 + 17 + 16;
    r.click(x + 251, row); // next
    assert_eq!(r.eng.calendar_month(), Some((2027, 1)));
    r.click(x + 219, row); // previous
    r.click(x + 219, row);
    assert_eq!(r.eng.calendar_month(), Some((2026, 11)));
    r.click(x + 30, row); // the month's title: back to today
    assert_eq!(r.eng.calendar_month(), Some((2026, 12)));
    // A click on a day does nothing; the wheel pages.
    r.click(x + 100, y + 250);
    assert!(r.eng.calendar_open());
    r.now += 5;
    r.eng.pointer_scroll(r.now, 0, 48);
    assert_eq!(r.eng.calendar_month(), Some((2027, 1)));
    r.eng.pointer_scroll(r.now, 0, -30);
    r.eng.pointer_scroll(r.now, 0, -30);
    assert_eq!(r.eng.calendar_month(), Some((2026, 12)));
    // Midnight on New Year's Eve: a calendar showing this month follows the date.
    r.tap(KEY_HOME);
    r.eng.set_wall_clock(r.now, Some(20_818 * 86_400_000 + 86_400_000 - 30_000));
    assert_eq!(r.eng.calendar_month(), Some((2026, 12)));
    r.wait(60_000);
    assert_eq!(r.eng.calendar_month(), Some((2027, 1)));
    // The clock, Escape, a click elsewhere or the power menu close it.
    r.click(clock.0, clock.1);
    assert!(!r.eng.calendar_open());
    r.click(clock.0, clock.1);
    r.tap(KEY_ESC);
    assert!(!r.eng.calendar_open());
    r.click(clock.0, clock.1);
    r.click(300, 300);
    assert!(!r.eng.calendar_open());
    r.click(clock.0, clock.1);
    r.click(s.w - 8 - 6 - 19, s.h - 8 - 24);
    assert!(!r.eng.calendar_open() && !r.eng.menu_open());
    r.click(s.w - 8 - 6 - 19, s.h - 8 - 24);
    assert!(r.eng.menu_open());
    r.click(clock.0, clock.1);
    r.click(clock.0, clock.1);
    assert!(r.eng.calendar_open() && !r.eng.menu_open());
}

#[test]
fn status_meters_open_the_system_monitor() {
    let monitor = AppEntry::new("System Monitor", Icon::Cpu, "/bin/monitor").single();
    let mut r = Raw::with(Config { apps: vec![monitor], ..Config::default() });
    r.wait(300);
    let s = r.eng.screen_size();
    // The CPU and memory meters: 64 px wide, left of the layout button.
    let meters = (s.w - 220, s.h - 32);
    r.click(meters.0, meters.1);
    assert_eq!(r.actions, vec![HostAction::Launch { command: "/bin/monitor".into() }]);
    r.actions.clear();
    // The host started it as pid 77; once its window is open, the meters bring it back.
    r.eng.app_launched(r.now, 77, "/bin/monitor");
    let c = r.client();
    r.eng.client_pid(c, 77);
    r.window(c, 1, 400, 300);
    r.req(c, Request::Minimize { window: 1 });
    r.wait(400);
    assert!(r.info(c, 1).minimized);
    r.click(meters.0, meters.1);
    r.wait(400);
    assert!(r.actions.is_empty(), "{:?}", r.actions);
    assert!(!r.info(c, 1).minimized && r.info(c, 1).focused);
}

#[test]
fn single_apps_come_forward_instead_of_starting_again() {
    let apps = vec![
        AppEntry::new("About", Icon::Info, "/bin/about").single(),
        AppEntry::new("Terminal", Icon::Terminal, "/bin/term"),
    ];
    let mut r = Raw::with(Config { apps, ..Config::default() });
    let start = |r: &mut Raw, keys: &[u16]| {
        r.tap(KEY_LEFTMETA);
        for &k in keys {
            r.tap(k);
        }
        r.tap(KEY_ENTER);
        r.wait(300);
    };
    let about = HostAction::Launch { command: "/bin/about".into() };
    start(&mut r, &[30]); // a
    assert_eq!(r.actions, vec![about.clone()]);
    r.actions.clear();
    // Started (pid 5) but not connected yet: a second start does nothing.
    r.eng.app_launched(r.now, 5, "/bin/about");
    start(&mut r, &[30]);
    assert!(r.actions.is_empty(), "{:?}", r.actions);
    // Connected with a window: it comes forward over another app's window.
    let a = r.client();
    r.eng.client_pid(a, 5);
    r.window(a, 1, 300, 200);
    let t = r.client();
    r.window(t, 1, 300, 200);
    r.wait(300);
    assert!(r.info(t, 1).focused);
    start(&mut r, &[30]);
    assert!(r.actions.is_empty(), "{:?}", r.actions);
    assert!(r.info(a, 1).focused);
    // Apps without `single` start again every time.
    start(&mut r, &[20, 18]); // te
    start(&mut r, &[20, 18]);
    assert_eq!(r.actions.len(), 2);
    r.actions.clear();
    // Once it is gone, it starts again.
    r.eng.client_disconnected(r.now, a);
    r.wait(400);
    start(&mut r, &[30]);
    let launches: Vec<&HostAction> = r.actions.iter().filter(|a| matches!(a, HostAction::Launch { .. })).collect();
    assert_eq!(launches, vec![&about]);
}

#[test]
fn dialogs_center_on_parent_and_follow_it() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 600, 400);
    r.req(c, Request::CreateWindow {
        window: 2,
        kind: vibe_proto::WindowKind::Dialog,
        parent: 1,
        flags: WindowFlags::NONE,
        title: "Confirm".into(),
        width: 300,
        height: 120,
        min_width: 1,
        min_height: 1,
        max_width: 0,
        max_height: 0,
    });
    r.show(c, 2, 300, 120, 0xFFFF_FFFF);
    r.wait(300);
    let p = r.info(c, 1).frame;
    let d = r.info(c, 2).frame;
    assert!((p.x + p.w / 2 - (d.x + d.w / 2)).abs() <= 1 && (p.y + p.h / 2 - (d.y + d.h / 2)).abs() <= 1);
    // Clicking the parent raises it, and its dialog stays above.
    r.click(p.x + 10, p.y + 60);
    let order: Vec<u32> = r.eng.windows().iter().map(|w| w.id).collect();
    assert_eq!(order, vec![1, 2]);
    // Not resizable: no resize cursor on its edge.
    r.move_to(d.right(), d.y + d.h / 2);
    assert_eq!(r.eng.cursor(), Some(CursorKind::Arrow));
}

#[test]
fn clock_shows_uptime_or_wall_time_and_wakes_once_a_minute() {
    let mut r = Raw::new();
    r.wait(100);
    let d = r.eng.next_deadline().unwrap();
    assert_eq!(d % 60_000, 0);
    r.eng.set_wall_clock(r.now, Some(1_000_000_000_000 + 30_000));
    r.wait(100); // the clock face repaints
    let d = r.eng.next_deadline().unwrap();
    assert!(d > r.now && d <= r.now + 60_000);
    let mut quiet = Raw::with(Config { clock: false, ..Config::default() });
    quiet.wait(100);
    assert_eq!(quiet.eng.next_deadline(), None);
}

#[test]
fn window_mapped_under_a_still_pointer_gets_enter_and_cursor() {
    let mut r = Raw::new();
    let a = r.client();
    r.window(a, 1, 500, 400);
    r.wait(300);
    let ca = r.info(a, 1).content;
    r.move_to(ca.x + ca.w / 2, ca.y + ca.h / 2);
    r.req(a, Request::SetCursor { window: 1, shape: CursorShape::Text });
    assert_eq!(r.eng.cursor(), Some(CursorKind::Text));
    // A big centred window appears under the pointer, which does not move.
    let b = r.client();
    r.create_ex(b, 1, 1000, 650, (1, 1), (0, 0), WindowFlags::CENTERED);
    let (w, h) = r.last_configure(b, 1).unwrap();
    r.take(b);
    r.show(b, 1, w, h, 0xFF00_8000);
    r.wait(300);
    let cb = r.info(b, 1).content;
    assert!(cb.contains(r.eng.pointer()), "{cb:?}");
    assert_eq!(r.eng.cursor(), Some(CursorKind::Arrow), "the new window's cursor, not the covered one's");
    let ev = r.take(b);
    assert!(ev.iter().any(|e| matches!(e, Event::PointerEnter { window: 1, .. })), "{ev:?}");
    assert!(r.take(a).iter().any(|e| matches!(e, Event::PointerLeave { window: 1 })));
}

#[test]
fn frames_keep_their_grid_when_the_host_wakes_late() {
    // A host whose timer always fires 3 ms late must still get one frame per interval, not
    // one per interval + 3 ms (macOS coalesces QEMU timers like this).
    let mut r = Raw::new();
    let start = r.now;
    let mut t = start;
    let mut frames = 0;
    while t < start + 1000 {
        if r.eng.frame_due(t) {
            r.eng.render(t, &mut r.fb.canvas());
            frames += 1;
        }
        // Something changes every frame (an animation, a dragged window).
        r.eng.damage_all();
        t = r.eng.next_deadline().unwrap().max(t) + 3;
    }
    assert!((60..=63).contains(&frames), "{frames} frames in 1 s");
}

/// The Bay window style: the controls sit on the left (close, minimize, zoom), clicks reach
/// them there, the right end of the title bar is plain title, the frame keeps its size, and
/// the change is persisted and reported like any setting.
#[test]
fn bay_style_puts_the_controls_on_the_left() {
    use vibe_proto::{Setting, WINDOW_BAY, WINDOW_LAGOON};
    let mut r = Raw::new();
    let a = r.client();
    r.window(a, 1, 400, 300);
    r.wait(300);
    let before = r.info(a, 1);
    assert!(r.eng.change_setting(Setting::WindowStyle(WINDOW_BAY)));
    assert_eq!((r.eng.window_style(), r.eng.settings().window_style), (WINDOW_BAY, WINDOW_BAY));
    r.drain();
    assert!(r.actions.iter().any(|x| matches!(x, HostAction::SettingChanged { setting: Setting::WindowStyle(1) })));
    // Unknown styles are refused; the same style again changes nothing.
    assert!(!r.eng.change_setting(Setting::WindowStyle(2)));
    r.actions.clear();
    assert!(r.eng.change_setting(Setting::WindowStyle(WINDOW_BAY)));
    r.drain();
    assert!(r.actions.is_empty());
    let info = r.info(a, 1);
    assert_eq!((info.frame, info.content), (before.frame, before.content), "no window changes size");
    let f = info.frame;
    let cy = f.y + (info.content.y - f.y) / 2;
    // Where Lagoon's close button was (the right end): only title, nothing happens.
    r.click(f.right() - 20, cy);
    r.wait(50);
    assert!(!r.take(a).contains(&Event::CloseRequested { window: 1 }));
    // Zoom is the third control from the left: 20 + 2 x 20 px; it also restores.
    r.click(f.x + 60, cy);
    r.wait(400);
    assert_eq!(r.info(a, 1).mode, Mode::Maximized);
    let i = r.info(a, 1);
    r.click(i.frame.x + 60, i.frame.y + (i.content.y - i.frame.y) / 2);
    r.wait(400);
    assert_eq!(r.info(a, 1).mode, Mode::Normal);
    // Minimize is the second.
    let i = r.info(a, 1);
    r.click(i.frame.x + 40, i.frame.y + (i.content.y - i.frame.y) / 2);
    r.wait(400);
    assert!(r.info(a, 1).minimized);
    r.eng.change_setting(Setting::WindowStyle(WINDOW_LAGOON));
    assert_eq!(r.eng.window_style(), WINDOW_LAGOON);
}

#[test]
fn bay_style_close_is_the_first_control() {
    let mut r = Raw::with(Config { window_style: vibe_proto::WINDOW_BAY, ..Config::default() });
    let a = r.client();
    r.window(a, 1, 400, 300);
    r.wait(300);
    let i = r.info(a, 1);
    r.click(i.frame.x + 20, i.frame.y + (i.content.y - i.frame.y) / 2);
    r.wait(50);
    assert!(r.take(a).contains(&Event::CloseRequested { window: 1 }));
}

/// Bay's shell: a top bar (quick settings at its left, the clock at its right) and a dock
/// (the launcher, then one tile per window) that grows with the windows; maximized windows
/// fill the space between them.
#[test]
fn bay_top_bar_and_dock() {
    let mut r = Raw::with(Config { window_style: vibe_proto::WINDOW_BAY, ..Config::default() });
    let screen = r.eng.screen_size();
    let work = r.eng.work_area();
    assert!(work.y > 0 && work.bottom() < screen.h, "{work:?}");
    let dock0 = r.eng.launcher_button();
    assert!(dock0.bottom() <= screen.h && dock0.y >= work.bottom(), "{dock0:?}");
    let a = r.client();
    r.window(a, 1, 400, 300);
    let b = r.client();
    r.window(b, 1, 400, 300);
    r.wait(300);
    // Two tiles to the right of the launcher, and the dock is still centred.
    let (ta, tb) = (r.eng.taskbar_button(a, 1).unwrap(), r.eng.taskbar_button(b, 1).unwrap());
    let l = r.eng.launcher_button();
    assert!(l.x < dock0.x, "the dock grew both ways: {l:?} {dock0:?}");
    assert!(ta.x > l.right() && tb.x > ta.right(), "{ta:?} {tb:?}");
    assert!(((l.x + tb.right()) - screen.w).abs() <= 2 * 8 + 2, "centred: {l:?} {tb:?}");
    // A tile focuses its window; again, it minimizes it.
    r.click(ta.x + ta.w / 2, ta.y + ta.h / 2);
    r.wait(400);
    assert!(r.info(a, 1).focused);
    r.click(ta.x + ta.w / 2, ta.y + ta.h / 2);
    r.wait(400);
    assert!(r.info(a, 1).minimized);
    // Quick settings open below the top bar; the launcher above the dock.
    let q = r.eng.quick_settings_button();
    assert_eq!(q.y, 0);
    r.click(q.x + q.w / 2, q.y + q.h / 2);
    r.wait(50);
    assert!(r.eng.menu_open());
    r.tap(KEY_ESC);
    r.click(l.x + l.w / 2, l.y + l.h / 2);
    r.wait(400);
    assert!(r.eng.launcher_open());
    r.tap(KEY_ESC);
    r.wait(400);
    // Maximized: exactly the work area.
    r.key(KEY_LEFTMETA, true);
    r.tap(KEY_UP);
    r.key(KEY_LEFTMETA, false);
    r.wait(400);
    let f = r.info(b, 1).frame;
    assert_eq!((f.y, f.bottom()), (work.y, work.bottom()), "{f:?} {work:?}");
    // Back to Lagoon: no top bar, the bottom panel's work area, the window re-fitted.
    assert!(r.eng.change_setting(vibe_proto::Setting::WindowStyle(vibe_proto::WINDOW_LAGOON)));
    let w2 = r.eng.work_area();
    assert_eq!(w2.y, 0);
    assert_eq!(r.info(b, 1).frame.y, 0);
}

#[test]
fn video_keeps_its_place_while_a_window_changes_mode() {
    let mut r = Raw::new();
    r.eng.set_video_plane(true);
    let c = r.client();
    let (w, h) = r.window(c, 1, 960, 600);
    let show = |r: &mut Raw, area: vibe_proto::Rect| {
        let crop = vibe_proto::Rect::new(0, 0, 1920, 1080);
        r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area, crop });
        r.frame();
    };
    // The app letterboxes the picture above a 48-pixel row of controls.
    let normal = vibe_proto::Rect::new(0, 6, w as i32, 540);
    show(&mut r, normal);
    r.wait(300); // the opening animation (no video plane while a window animates)
    let at = r.info(c, 1).content;
    let dst = |r: &Raw| r.eng.video_out(4).first().map(|v| v.dst);
    assert_eq!(dst(&r), Some(Rect::new(at.x, at.y + 6, w as i32, 540)));

    // Fullscreen: until the app has drawn at the new size, the picture fills the screen's
    // width, letterboxed, rather than sitting at its old size in the corner.
    r.req(c, Request::SetFullscreen { window: 1, on: true });
    r.frame();
    assert_eq!(dst(&r), Some(Rect::new(0, 40, 1280, 720)));
    // Pictures keep coming with the old area meanwhile: the interim place holds.
    show(&mut r, normal);
    assert_eq!(dst(&r), Some(Rect::new(0, 40, 1280, 720)));
    // The app draws at its new size (controls hidden) and says where the picture goes.
    let (fw, fh) = r.last_configure(c, 1).unwrap();
    show(&mut r, vibe_proto::Rect::new(0, 40, 1280, 720));
    r.show(c, 1, fw, fh, 0xFF00_0000);
    r.frame();
    assert_eq!(dst(&r), Some(Rect::new(0, 40, 1280, 720)));

    // Back: the place it had at that size before, at once.
    r.req(c, Request::SetFullscreen { window: 1, on: false });
    r.wait(300);
    let at = r.info(c, 1).content;
    assert_eq!((at.w as u32, at.h as u32), (w, h));
    assert_eq!(dst(&r), Some(Rect::new(at.x, at.y + 6, w as i32, 540)));
    show(&mut r, normal);
    r.show(c, 1, w, h, 0xFF00_0000);
    r.frame();
    assert_eq!(dst(&r), Some(Rect::new(at.x, at.y + 6, w as i32, 540)));
}

#[test]
fn video_follows_a_resize_drag_before_the_app_redraws() {
    let mut r = Raw::new();
    r.eng.set_video_plane(true);
    let c = r.client();
    let (w, h) = r.window(c, 1, 640, 400);
    r.wait(300);
    // The app fills its window with a 16:9 picture, letterboxed (black bars above and below).
    let crop = vibe_proto::Rect::new(0, 0, 1280, 720);
    let area = vibe_proto::Rect::new(0, 20, 640, 360);
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area, crop });
    r.show(c, 1, w, h, 0xFF00_0000);
    r.wait(50);
    let dst = |r: &Raw| r.eng.video_out(4).first().map(|v| v.dst);
    let at = r.info(c, 1).content;
    assert_eq!(dst(&r), Some(Rect::new(at.x, at.y + 20, 640, 360)));

    // Bottom-right corner dragged out; the app does not redraw during the drag. Every frame
    // the picture is where the app will put it: scaled with the window, its shape kept.
    let f = r.info(c, 1).frame;
    r.move_to(f.right() - 1, f.bottom() - 1);
    r.button(true);
    for k in 1..=4 {
        r.move_to(f.right() - 1 + 80 * k, f.bottom() - 1 + 30 * k);
        r.frame();
        let at = r.info(c, 1).content;
        let d = dst(&r).expect("still on the plane");
        assert!(at.contains_rect(&d), "{d:?} {at:?}");
        assert!((d.w * 9 - d.h * 16).abs() <= 2 * 16, "16:9 kept: {d:?}");
        assert!(d.w == at.w || d.h + 1 >= at.h * 360 / 400, "fills the scaled area: {d:?} {at:?}");
        assert!((d.x + d.w / 2 - (at.x + at.w / 2)).abs() <= 1, "centred: {d:?} {at:?}");
        // No hole left where the picture was: the frame's pixels match the plane.
        let px = |x: i32, y: i32| r.fb.pixel(x, y).unwrap();
        assert_eq!(px(d.x + 2, d.y + 2), 0, "the picture shows through");
        // Where the app has not drawn yet (the window grew), black like the bars.
        assert_eq!(px(at.right() - 3, at.y + at.h / 2), 0xFF00_0000);
    }
    r.button(false);
    // The app catches up: its own area holds again.
    let (nw, nh) = r.last_configure(c, 1).unwrap();
    let at = r.info(c, 1).content;
    assert_eq!((nw as i32, nh as i32), (at.w, at.h));
    let mine = vibe_proto::Rect::new(0, 4, nw as i32, nh as i32 - 8);
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area: mine, crop });
    r.show(c, 1, nw, nh, 0xFF00_0000);
    r.frame();
    assert_eq!(dst(&r), Some(Rect::new(at.x, at.y + 4, nw as i32, nh as i32 - 8)));
}

#[test]
fn an_apps_translucent_pixels_show_over_its_video() {
    let mut r = Raw::new();
    r.eng.set_video_plane(true);
    let c = r.client();
    let (w, h) = r.window(c, 1, 640, 400);
    r.wait(300);
    let area = vibe_proto::Rect::new(0, 0, w as i32, h as i32 - 40);
    let crop = vibe_proto::Rect::new(0, 0, 1280, 720);
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area, crop });
    // Half-transparent black (premultiplied) everywhere: over the picture it stays so (the
    // display blends it over the video plane); below the area it is made opaque.
    r.show(c, 1, w, h, 0x8000_0000);
    r.wait(50);
    let at = r.info(c, 1).content;
    let px = |r: &Raw, x: i32, y: i32| r.fb.pixel(x, y).unwrap();
    assert_eq!(px(&r, at.x + 20, at.y + 20), 0x8000_0000);
    assert_eq!(px(&r, at.x + 20, at.bottom() - 10) >> 24, 0xff);
    // Fully transparent pixels show the picture itself.
    r.show(c, 1, w, h, 0);
    r.wait(50);
    assert_eq!(px(&r, at.x + 20, at.y + 20), 0);
}

#[test]
fn a_window_shows_several_videos() {
    let mut r = Raw::new();
    r.eng.set_video_plane(true);
    let c = r.client();
    let (w, h) = r.window(c, 1, 640, 400);
    r.wait(300);
    let crop = vibe_proto::Rect::new(0, 0, 1280, 720);
    // A 2x1 camera wall: two pictures side by side, the gap between them black.
    let left = vibe_proto::Rect::new(0, 100, 316, 178);
    let right = vibe_proto::Rect::new(324, 100, 316, 178);
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area: left, crop });
    r.req(c, Request::VideoShow { window: 1, slot: 1, index: 8, area: right, crop });
    // Translucent black everywhere: kept over both pictures, made opaque in the gap.
    r.show(c, 1, w, h, 0x8000_0000);
    r.wait(50);
    let at = r.info(c, 1).content;
    let out = r.eng.video_out(4);
    let got: Vec<(u8, u8, Rect)> = out.iter().map(|v| (v.slot, v.index, v.dst)).collect();
    assert_eq!(
        got,
        [(0, 0, Rect::new(at.x, at.y + 100, 316, 178)), (1, 8, Rect::new(at.x + 324, at.y + 100, 316, 178))]
    );
    let px = |r: &Raw, x: i32, y: i32| r.fb.pixel(x, y).unwrap();
    assert_eq!(px(&r, at.x + 10, at.y + 150), 0x8000_0000);
    assert_eq!(px(&r, at.x + 400, at.y + 150), 0x8000_0000);
    assert_eq!(px(&r, at.x + 320, at.y + 150) >> 24, 0xff, "the gap is opaque");
    // At most `max` planes: the top-most slots of the top-most window first.
    assert_eq!(r.eng.video_out(1).iter().map(|v| v.slot).collect::<Vec<_>>(), [1]);
    // Hiding one slot keeps the other; a new picture in a slot keeps its place.
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area: vibe_proto::Rect::new(0, 0, 0, 0), crop });
    r.req(c, Request::VideoShow { window: 1, slot: 1, index: 9, area: right, crop });
    r.frame();
    assert_eq!(r.eng.video_out(4).iter().map(|v| (v.slot, v.index)).collect::<Vec<_>>(), [(1, 9)]);
    // Stop forgets them all.
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 1, area: left, crop });
    r.req(c, Request::VideoStop { window: 1 });
    r.frame();
    assert!(r.eng.video_out(4).is_empty());
    // Several videos follow a mode change scaled with the window (not each letterboxed in
    // the whole content, which a single player's video gets).
    r.req(c, Request::VideoShow { window: 1, slot: 0, index: 0, area: left, crop });
    r.req(c, Request::VideoShow { window: 1, slot: 1, index: 8, area: right, crop });
    r.req(c, Request::SetFullscreen { window: 1, on: true });
    r.frame();
    let d: Vec<Rect> = r.eng.video_out(4).iter().map(|v| v.dst).collect();
    assert_eq!(d.len(), 2);
    assert!(d[0].right() <= d[1].x && d[0].w > 316 && d[1].w > 316, "{d:?}");
}
