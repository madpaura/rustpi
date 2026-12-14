//! Several screens: an 800x600 primary with a 640x480 screen to its right. Windows maximize
//! and go fullscreen on the screen they are on, the pointer never leaves the screens (no dead
//! corner below the smaller one), dragging across the shared edge does not snap, and the
//! per-screen incremental frames equal a full repaint of each screen.

#![allow(dead_code)]

#[path = "../../ui/examples/common/harness.rs"]
mod harness;
#[path = "../examples/common/sim.rs"]
mod sim;

use sim::*;
use vibe_gfx::Rect;
use vibe_wm::keymap::evdev::*;
use vibe_wm::{Config, Mode, Size};

const SECOND: Rect = Rect::new(800, 0, 640, 480);

fn two_screens() -> Sim {
    let mut s = Sim::new(Config { screen: Size::new(800, 600), ..Config::default() });
    s.set_outputs(&[SECOND]);
    s.spawn(Box::new(Painter::new(300, 200, 0x406080)), 0);
    s.settle();
    s
}

fn only_window(s: &Sim) -> vibe_wm::WindowInfo {
    let w = s.eng.windows();
    assert_eq!(w.len(), 1);
    w[0].clone()
}

/// Drags the window by its title bar so its centre lands at `(x, y)`.
fn move_window_to(s: &mut Sim, x: i32, y: i32) {
    let f = only_window(s).frame;
    let grab = (f.x + f.w / 2, f.y + 12);
    s.drag(grab, (x, y - f.h / 2 + 12), 8, true);
    s.settle();
}

#[test]
fn screens_and_the_desktop() {
    let s = two_screens();
    assert_eq!(s.eng.outputs(), &[Rect::new(0, 0, 800, 600), SECOND]);
    assert_eq!(s.eng.desktop(), Rect::new(0, 0, 1440, 600));
}

#[test]
fn pointer_stays_on_a_screen() {
    let mut s = two_screens();
    // Below the smaller screen: onto its bottom row.
    s.move_to(1300, 590);
    assert_eq!(s.eng.pointer(), vibe_gfx::Point::new(1300, 479));
    // Past the desktop's right edge.
    s.move_to(5000, 100);
    assert_eq!(s.eng.pointer(), vibe_gfx::Point::new(1439, 100));
    // On the primary, anything inside it.
    s.move_to(10, 595);
    assert_eq!(s.eng.pointer(), vibe_gfx::Point::new(10, 595));
}

#[test]
fn maximize_and_fullscreen_on_the_second_screen() {
    let mut s = two_screens();
    move_window_to(&mut s, 1100, 240);
    let f = only_window(&s).frame;
    assert!(SECOND.contains(vibe_gfx::Point::new(f.x + f.w / 2, f.y + f.h / 2)), "{f:?}");
    // Maximized: the whole second screen (the panel lives on the primary).
    s.combo(&[KEY_LEFTMETA], KEY_UP);
    s.settle();
    let w = only_window(&s);
    assert_eq!((w.mode, w.frame), (Mode::Maximized, SECOND));
    s.combo(&[KEY_LEFTMETA], KEY_DOWN);
    s.settle();
    // Fullscreen: the screen it is on.
    s.combo(&[KEY_LEFTALT], KEY_F11);
    s.settle();
    let w = only_window(&s);
    assert_eq!((w.mode, w.frame), (Mode::Fullscreen, SECOND));
}

#[test]
fn the_shared_edge_does_not_snap_the_outer_ones_do() {
    let mut s = two_screens();
    // Dropped on the edge between the screens: still a normal window.
    let f = only_window(&s).frame;
    s.drag((f.x + f.w / 2, f.y + 12), (799, 300), 8, true);
    s.settle();
    assert_eq!(only_window(&s).mode, Mode::Normal);
    // The desktop's outer right edge (on the second screen) tiles there.
    let f = only_window(&s).frame;
    s.drag((f.x + f.w / 2, f.y + 12), (1439, 300), 8, true);
    s.settle();
    let w = only_window(&s);
    assert_eq!(w.mode, Mode::TiledRight);
    assert_eq!(w.frame, Rect::new(800 + 320, 0, 320, 480));
}

#[test]
fn incremental_frames_equal_full_repaints_on_each_screen() {
    // Every frame of this session is compared with a full repaint, screen by screen.
    let mut s = Sim::new(Config { screen: Size::new(800, 600), ..Config::default() });
    s.set_outputs(&[SECOND]);
    s.check = true;
    s.prefix = "outputs".into();
    s.spawn(Box::new(Painter::new(300, 200, 0x406080)), 0);
    s.spawn(Box::new(Painter::new(220, 160, 0x804030)), 0);
    s.settle();
    for (x, y) in [(1100, 240), (400, 300), (1200, 100), (790, 200), (300, 450), (1430, 470)] {
        let f = s.eng.windows()[0].frame;
        s.drag((f.x + f.w / 2, f.y + 12), (x, y), 6, true);
        s.settle();
        s.combo(&[KEY_LEFTMETA], KEY_UP);
        s.settle();
        s.combo(&[KEY_LEFTMETA], KEY_DOWN);
        s.settle();
        s.combo(&[KEY_LEFTALT], KEY_TAB);
        s.settle();
    }
    assert!(s.checks > 50, "only {} frames checked", s.checks);
}

#[test]
fn a_screen_on_the_left_has_negative_coordinates() {
    // The other screen to the primary's left: the desktop starts below zero, the pointer goes
    // there, windows maximize on it, and every frame still equals a full repaint.
    let left = Rect::new(-640, 0, 640, 480);
    let mut s = Sim::new(Config { screen: Size::new(800, 600), ..Config::default() });
    s.set_outputs(&[left]);
    s.check = true;
    s.prefix = "outputs-left".into();
    s.spawn(Box::new(Painter::new(300, 200, 0x406080)), 0);
    s.settle();
    assert_eq!(s.eng.desktop(), Rect::new(-640, 0, 1440, 600));
    s.move_to(-5000, 590);
    assert_eq!(s.eng.pointer(), vibe_gfx::Point::new(-640, 479));
    move_window_to(&mut s, -300, 240);
    s.combo(&[KEY_LEFTMETA], KEY_UP);
    s.settle();
    let w = only_window(&s);
    assert_eq!((w.mode, w.frame), (Mode::Maximized, left));
    s.combo(&[KEY_LEFTMETA], KEY_DOWN);
    s.settle();
    assert!(s.checks > 5, "only {} frames checked", s.checks);
}

#[test]
fn back_to_one_screen_brings_windows_home() {
    let mut s = two_screens();
    move_window_to(&mut s, 1100, 240);
    // Mirrored, or the screen unplugged: the desktop is the primary alone again.
    s.set_outputs(&[]);
    s.settle();
    let f = only_window(&s).frame;
    assert!(Rect::new(0, 0, 800, 600).contains(vibe_gfx::Point::new(f.x + f.w / 2, f.y + 12)), "{f:?}");
}
