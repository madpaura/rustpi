//! The engine's deadlines split into the frame part and the rest: a host that holds a due frame
//! back (late latching on a vertical-sync display) arms its timer for `tick_deadline` and its
//! own start instant, never for a frame deadline that stays "now".

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_wm::*;

fn settled() -> Raw {
    let mut r = Raw::with(Config {
        software_cursor: true,
        ..Config::default()
    });
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(2000);
    r
}

#[test]
fn idle_has_no_frame_deadline() {
    let r = settled();
    assert_eq!(r.eng.frame_deadline(), None);
    let tick = r.eng.tick_deadline().expect("the clock's minute");
    assert!(tick > r.now);
    assert_eq!(r.eng.next_deadline(), Some(tick));
}

#[test]
fn a_due_frame_is_the_frame_deadline_only() {
    let mut r = settled();
    let tick = r.eng.tick_deadline();
    r.move_to(300, 200);
    r.eng.tick(r.now);
    // Due now (the last frame was long ago): the frame deadline is "now"...
    let f = r.eng.frame_deadline().expect("a frame is wanted");
    assert!(f <= r.now);
    assert!(r.eng.frame_due(r.now));
    assert_eq!(r.eng.next_deadline(), Some(f));
    // ...and the other deadlines are unchanged by it: holding the frame does not spin.
    assert_eq!(r.eng.tick_deadline(), tick);
    // Held for 10 ms: still due, the tick deadline still in the future.
    r.now += 10;
    r.eng.tick(r.now);
    assert!(r.eng.frame_due(r.now));
    assert!(r.eng.tick_deadline().is_none_or(|t| t > r.now));
    r.frame();
    assert_eq!(r.eng.frame_deadline(), None);
    assert_eq!(r.eng.next_deadline(), tick);
}

#[test]
fn the_frame_grid_is_in_the_frame_deadline() {
    let mut r = settled();
    r.move_to(300, 200);
    r.frame();
    let last = r.now;
    r.move_to(310, 205);
    r.eng.tick(r.now);
    assert_eq!(r.eng.frame_deadline(), Some(last + 16));
    assert!(!r.eng.frame_due(r.now));
    assert_eq!(
        r.eng.next_deadline(),
        Some(r.eng.tick_deadline().map_or(last + 16, |t| t.min(last + 16)))
    );
}

#[test]
fn heavy_frames_are_known_before_they_render() {
    let mut r = settled();
    assert!(!r.eng.animating());
    assert_eq!(r.eng.pending_damage_area(), 0);
    // Pointer motion: the cursor's old and new places only.
    r.move_to(300, 200);
    let a = r.eng.pending_damage_area();
    assert!(a > 0 && a < 64 * 64 * 4, "{a}");
    r.frame();
    // The launcher opening animates.
    r.key(vibe_wm::keymap::evdev::KEY_LEFTMETA, true);
    r.key(vibe_wm::keymap::evdev::KEY_LEFTMETA, false);
    r.eng.tick(r.now);
    assert!(r.eng.launcher_open());
    assert!(r.eng.animating());
    r.wait(2000);
    assert!(!r.eng.animating());
}
