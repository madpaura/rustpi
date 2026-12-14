//! Appearance -> Accent colour: a row of round swatches, one per `vibe_proto::ACCENTS` entry,
//! drawn in the current theme's variant of each colour (`vibe_ui::ACCENTS`). A click, or the
//! arrow keys with the row focused, picks one; the compositor applies it to the shell and every
//! app at once and saves it (`accent` in desktop.conf).

use alloc::string::String;

use vibe_proto::ACCENTS;
use vibe_ui::*;

use crate::Msg;

/// Swatch diameter and the gap between swatches (logical units).
const DOT: i32 = 28;
const GAP: i32 = 14;
/// Room around a swatch for its selection ring.
const PAD: i32 = 5;

#[derive(Default)]
pub struct Ids {
    pub row: WidgetId,
    pub name: WidgetId,
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut Ids, accent: u8) {
    b.card().spacing(10).children(|b| {
        b.heading("Accent colour");
        b.caption("Buttons, switches, sliders, selections and the focus ring, in the desktop and every app.")
            .wrap();
        b.canvas(Color::TRANSPARENT)
            .height(DOT + 2 * PAD)
            .align(Align::Stretch)
            .focusable()
            .cursor(CursorShape::Pointer)
            .on_event(Msg::Accent)
            .bind(&mut ids.row);
        b.label(&name(accent)).small().dim().bind(&mut ids.name);
    });
}

/// "Teal".
pub fn name(accent: u8) -> String {
    let n = ACCENTS.get(accent as usize).copied().unwrap_or(ACCENTS[0]);
    let mut s = String::from(n);
    if let Some(f) = s.get_mut(..1) {
        f.make_ascii_uppercase();
    }
    s
}

/// The swatch under `x` (canvas coordinates), at scale `px`.
pub fn at(x: i32, px: impl Fn(i32) -> i32) -> Option<u8> {
    let step = px(DOT + GAP);
    let i = (x - px(PAD) + px(GAP) / 2).div_euclid(step.max(1));
    (0..ACCENTS.len() as i32).contains(&i).then_some(i as u8)
}

/// What the row shows: the selected accent, the one under the pointer, keyboard focus.
pub struct State {
    pub selected: u8,
    pub hover: Option<u8>,
    pub focused: bool,
    pub dark: bool,
}

pub fn draw(d: &mut CanvasDraw<'_>, st: &State) {
    let theme = d.theme;
    let px = |v: i32| theme.px(v);
    let size = d.size();
    d.canvas.clear(Color::TRANSPARENT);
    let (r, pad, step) = (px(DOT) as f32 / 2.0, px(PAD), px(DOT + GAP));
    let cy = size.h as f32 / 2.0;
    let ring = d.theme.colors.text;
    let focus = d.theme.colors.accent;
    let bg = d.theme.colors.surface;
    for (i, &(light, dark)) in vibe_ui::ACCENTS.iter().enumerate() {
        let c = if st.dark { dark } else { light };
        let cx = (pad + i as i32 * step) as f32 + r;
        let sel = st.selected as usize == i;
        if sel || st.hover == Some(i as u8) {
            // A ring in the text colour (the focus colour when the row has focus) with a gap.
            let rc = if sel && st.focused { focus } else if sel { ring } else { ring.fade(90) };
            d.canvas.fill_circle(cx, cy, r + px(4) as f32, rc);
            d.canvas.fill_circle(cx, cy, r + px(2) as f32, bg);
        }
        d.canvas.fill_circle(cx, cy, r, c);
        if sel {
            d.icons.draw_centered(&mut d.canvas, Icon::Check, Rect::new((cx - r) as i32, (cy - r) as i32, px(DOT), px(DOT)), px(16), if st.dark { Color::BLACK.fade(200) } else { Color::WHITE });
        }
    }
}
