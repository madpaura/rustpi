//! Password fields: what is typed is never drawn, copied or cut, and word-wise editing does not
//! reveal where its spaces are.

use vibe_gfx::Surface;
use vibe_ui::*;

#[path = "../examples/common/harness.rs"]
mod harness;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Changed,
}

struct Env {
    ui: Ui<Msg>,
    surface: Surface<'static>,
    now: u64,
    field: WidgetId,
}

impl Env {
    fn new(password: bool) -> Env {
        let mut ui = Ui::new(Theme::light(harness::fonts()), Size::new(300, 60));
        let mut field = WidgetId::NONE;
        ui.build(|b| {
            let f = b.text_field("").on_change(Msg::Changed);
            let f = if password { f.password() } else { f };
            f.fill().bind(&mut field);
        });
        ui.focus(field);
        let mut e = Env {
            ui,
            surface: Surface::new(300, 60),
            now: 1000,
            field,
        };
        e.ev(Event::Tick);
        e
    }

    fn ev(&mut self, ev: Event) {
        self.now += 20;
        self.ui.handle_event(ev, self.now);
        while self.ui.next_message().is_some() {}
    }

    fn key(&mut self, k: Key, m: Modifiers) {
        self.ev(Event::KeyDown { key: k, mods: m });
        self.ev(Event::KeyUp { key: k, mods: m });
    }

    fn typ(&mut self, s: &str) {
        for c in s.chars() {
            self.ev(Event::Text(c));
        }
    }

    /// The field's pixels, the caret's blink settled (on).
    fn pixels(&mut self) -> Vec<u32> {
        self.now += 20_000;
        self.ui.handle_event(Event::Tick, self.now);
        self.ui.paint(&mut self.surface.canvas());
        self.surface.pixels().to_vec()
    }
}

#[test]
fn shows_dots_not_text() {
    let mut a = Env::new(true);
    a.typ("hunter2 x");
    let mut b = Env::new(true);
    b.typ("WWWWWWWWW");
    assert_eq!(a.ui.text(a.field), "hunter2 x");
    assert_eq!(
        a.pixels(),
        b.pixels(),
        "same length, same picture: the text is not drawn"
    );
    let mut plain = Env::new(false);
    plain.typ("hunter2 x");
    assert_ne!(a.pixels(), plain.pixels());
}

#[test]
fn no_copy_or_cut() {
    let mut e = Env::new(true);
    e.typ("secret pw");
    e.key(Key::Char('a'), Modifiers::CTRL);
    e.key(Key::Char('c'), Modifiers::CTRL);
    e.key(Key::Char('x'), Modifiers::CTRL);
    assert!(
        !e.ui
            .take_requests()
            .iter()
            .any(|r| matches!(r, Request::SetClipboard(_)))
    );
    assert_eq!(e.ui.text(e.field), "secret pw", "cut did nothing");
}

#[test]
fn word_editing_takes_the_whole_field() {
    let mut e = Env::new(true);
    e.typ("two words");
    // Ctrl+Left goes to the start (not to "words"), so typing lands at the very beginning.
    e.key(Key::Left, Modifiers::CTRL);
    e.typ(">");
    assert_eq!(e.ui.text(e.field), ">two words");
    // Ctrl+Backspace at the end removes everything, not just the last word.
    e.key(Key::End, Modifiers::NONE);
    e.key(Key::Backspace, Modifiers::CTRL);
    assert_eq!(e.ui.text(e.field), "");
}
