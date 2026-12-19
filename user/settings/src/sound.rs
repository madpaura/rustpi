//! The Sound page: where sound goes and how loud, desktop settings like the theme (saved by the
//! compositor in `/data/etc/desktop.conf`, reported to every app that watches the settings).
//! The Video app follows them live while it plays.

use alloc::format;
use alloc::string::String;

use vibe_app::{SOUND_AUTO, SOUND_LAST, Settings};
use vibe_ui::*;

use crate::Msg;
use crate::pages::page;

/// The outputs, in the order of [`vibe_proto::Settings::sound_output`] values.
const OUTPUTS: [&str; 5] = [
    "Automatic \u{2014} HDMI when the monitor plays sound, else the headphone jack",
    "Headphone jack",
    "HDMI",
    "Bluetooth \u{2014} the connected headphones or speaker (pair them on the Bluetooth page)",
    "Remote desktop \u{2014} the speakers of the computer connected over RDP",
];

#[derive(Default)]
pub struct SoundIds {
    pub output: WidgetId,
    pub volume: WidgetId,
    pub volume_value: WidgetId,
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut SoundIds, s: &Settings, pi: bool) -> WidgetId {
    page(
        b,
        "Sound",
        "Where sound plays and how loud. Changes apply at once, also to a video that is playing.",
        |b| {
            if !pi {
                b.card().children(|b| {
                    b.row()
                        .spacing(10)
                        .align_items(Align::Center)
                        .children(|b| {
                            b.icon(Icon::Info, 18).tone(Tone::Accent);
                            b.label(
                                "This computer has no sound output yet: these settings are \
                                 used on a Raspberry Pi.",
                            )
                            .wrap()
                            .fill();
                        });
                });
            }
            b.card().spacing(10).children(|b| {
                b.heading("Output");
                b.radio(&OUTPUTS, Some(s.sound_output.min(SOUND_LAST) as usize))
                    .on_select(Msg::SoundOutput)
                    .bind(&mut ids.output);
            });
            b.card().spacing(10).children(|b| {
                b.heading("Volume");
                b.row()
                    .spacing(12)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.icon(Icon::VolumeMute, 18).tone(Tone::Accent);
                        b.slider(0.0, 100.0, s.volume as f32)
                            .step(5.0)
                            .fill()
                            .on_change(Msg::Volume)
                            .bind(&mut ids.volume);
                        b.icon(Icon::Volume, 18).tone(Tone::Accent);
                        b.label(&volume_text(s.volume))
                            .width(72)
                            .text_align(TextAlign::Right)
                            .bind(&mut ids.volume_value);
                    });
                b.caption(
                    "Up and down in the Video window change it too; O there changes the output.",
                )
                .wrap();
            });
        },
    )
}

/// Shows what the compositor reports.
pub fn apply(ui: &mut Ui<Msg>, ids: &SoundIds, s: &Settings) {
    let out = if s.sound_output > SOUND_LAST {
        SOUND_AUTO
    } else {
        s.sound_output
    };
    ui.set_selected(ids.output, Some(out as usize));
    ui.set_value(ids.volume, s.volume as f32);
    ui.set_text(ids.volume_value, &volume_text(s.volume));
}

/// "70 %", "Muted".
pub fn volume_text(v: u8) -> String {
    if v == 0 {
        String::from("Muted")
    } else {
        format!("{v} %")
    }
}
