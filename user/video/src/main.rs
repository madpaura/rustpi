//! video: plays H.264 MP4 files on the machine's hardware decoder (the launcher's "Video"; it
//! needs the `media` capability): the Raspberry Pi firmware's (MMAL, [`player`]) or the Amlogic
//! boards' (`vibe_rt::vdec`, [`hw`]: NV12 pictures, no sound there, the pictures timed by the
//! monotonic clock), whichever the machine has.
//!
//! `video [FILE]` opens a window and plays FILE (else asks for one); `video --bench FILE`
//! decodes the whole file as fast as the decoder goes and logs the rate.
//!
//! A decode thread ([`player`]) keeps a few pictures ahead; the window shows the one due at the
//! playback clock (a timer set for the next picture's time: no polling while paused),
//! letterboxed in the whole window. Where the display has a video plane (the Raspberry Pi's
//! HVS) the picture never touches the CPU: the decoder writes it into shared memory and the
//! compositor has the display scale and convert it under the window, which is transparent
//! there. Elsewhere it is converted from I420 into the canvas.
//!
//! The controls ([`overlay`]) are drawn over the picture, as on video sites: they come up with
//! the pointer or a key and fade after a few seconds of playing (the pointer hides with them in
//! fullscreen). A click plays/pauses, a double click or F fills the screen; the bar seeks
//! (dragged, it seeks where it is let go). Keys: Space/K, Left/Right (5 s), J/L (10 s),
//! Home/End, 0..9 (tenths), Up/Down (volume), M (mute), O (sound output), F, Escape, Ctrl+O,
//! `?` (the list). The open dialog pauses and hides the picture while it is up (on a video
//! plane it would cover the dialog, which is drawn in the window).
//!
//! Sound ([`sound`]: the movie's AAC track, or a WAV file) follows the desktop's sound settings
//! (Settings -> Sound), live: the output and volume keys change them for the whole desktop.
//! The window's clock is the sound's; without sound output nothing is decoded for it and the
//! clock is the monotonic one.
//!
//! `videomeasure` on the kernel command line runs [`measure`]'s script on the film (the bench).

#![no_std]
#![no_main]

extern crate alloc;

mod decoder;
mod gpumem;
mod hevc;
mod hw;
mod measure;
mod overlay;
mod player;
mod sound;
mod stress;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog};
use vibe_app::{
    Context, SOUND_BLUETOOTH, SOUND_HDMI, SOUND_HEADPHONES, SOUND_LAST, SOUND_REMOTE, Setting,
    Settings,
    WindowOptions,
};
use vibe_gfx::yuv::{I420, draw_i420};
use vibe_rt::abi::obj;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Handle, println, process, thread};
use vibe_ui::*;

use overlay::{Hit, Layout, Overlay, Sign, View};
use player::{Frame, Shared};

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Tick(u32),
    /// The double-click interval after a click ended with no second one (its generation).
    Click(u32),
    /// The controls may hide now (their generation).
    Hide(u32),
    /// One step of the controls' fade (its generation).
    Fade(u32),
    /// The sign in the middle goes (its generation).
    SignEnd(u32),
    Opened(Option<String>),
    Dialog(DialogMsg),
    Canvas(CanvasEvent),
    /// The compositor's answer: the formats the display's video plane takes (0: none).
    VideoFormats(u32),
    /// `videomeasure`: a timed step of the script (the pause's end, the quit).
    Measure(u32),
    /// The desktop settings (sound output and volume).
    Settings(Settings),
    /// `videostress`: the next random step.
    Stress,
}

impl From<DialogMsg> for Msg {
    fn from(m: DialogMsg) -> Msg {
        Msg::Dialog(m)
    }
}

/// Zero copy: how long a replaced picture's buffer stays out of the decoder's hands (the
/// compositor may be drawing a frame when the new picture arrives: up to ~80 ms during a
/// resize drag, measured; then the display takes it at its next refresh). How many are kept
/// at most is the decoder's to say (`State::held_max`: its buffers must still do).
const HOLD_MS: u64 = 120;

/// `Msg::Measure` steps.
const MEASURE_RESUME: u32 = 1;
const MEASURE_QUIT: u32 = 2;

/// Two clicks on the picture within this time and distance are a double click.
const DOUBLE_CLICK_MS: u64 = 400;
const DOUBLE_CLICK_PX: i32 = 8;
/// The controls stay this long after the last pointer move or key while playing.
const HIDE_MS: u64 = 2500;
/// The fade: one step every `FADE_STEP_MS`, `FADE_STEP` of 255 each (about 200 ms).
const FADE_STEP_MS: u64 = 16;
const FADE_STEP: u8 = 20;
/// How long the sign in the middle stays.
const SIGN_MS: u64 = 700;

struct Player {
    dialogs: Dialogs<Msg>,
    canvas: WidgetId,
    overlay: Overlay,
    /// What the top of the window says: the file, its description, or a message.
    title: String,
    /// The pointer over the canvas (canvas coordinates).
    pointer: Option<Point>,
    hide_gen: u32,
    fade_gen: u32,
    fading: bool,
    sign_gen: u32,
    /// The pointer is hidden (fullscreen, controls faded out).
    cursor_hidden: bool,
    /// The volume to come back to after a mute.
    unmute: Option<u8>,
    /// A click on the picture waiting to see whether a second one makes it a double click:
    /// when and where, and its generation.
    click: Option<(u64, Point)>,
    click_gen: u32,
    /// Playback was paused for the open dialog: it resumes if the dialog is cancelled.
    resume_after_dialog: bool,
    resource: Option<Handle>,
    cx: Context<Msg>,
    /// Pictures go to the display's video plane (`None`: the compositor did not answer yet).
    zero_copy: Option<bool>,
    /// The formats the display's video plane takes (`None`: no answer yet).
    formats: Option<u32>,
    /// `videomeasure`: the script and its statistics.
    measure: Option<measure::Measure>,
    /// `videostress`: random pauses and seeks.
    stress: Option<stress::Stress>,
    shared: Option<Arc<Shared>>,
    /// The decode threads, pictures and sound (joined when they are replaced and when the
    /// window closes: they give the hardware back on their way out).
    threads: Vec<thread::JoinHandle<()>>,
    /// The picture on screen, and (zero copy) the ones it replaced, oldest first, with when:
    /// the display may still be showing them until it has taken the new one, so a buffer goes
    /// back to the decoder only [`HOLD_MS`] later. Pictures shown in a burst (catching up
    /// after a slow moment) are only milliseconds apart: counting them is not enough.
    current: Option<Frame>,
    previous: VecDeque<(Frame, Instant)>,
    /// Show the next picture at once (a start, a seek).
    first: bool,
    /// The desktop's sound output and volume (`None` until the compositor reports them).
    sound: Option<(u8, u8)>,
    /// Zero copy: the canvas area the picture was last shown in.
    video_area: Option<vibe_gfx::Rect>,
    playing: bool,
    /// Playback clock: position `base_us` at instant `started`.
    base_us: i64,
    started: Instant,
    generation: u32,
    /// Timer generation (a stale tick is ignored).
    tick_gen: u32,
    duration_us: i64,
    shown_secs: i64,
    /// Playback statistics, logged every 5 s: pictures shown, dropped as late, drawing time.
    stat_shown: u32,
    stat_late: u32,
    stat_draw_us: u64,
    stat_since: Instant,
}

impl Player {
    /// The sound threads' form of the desktop's sound settings.
    fn sound_state(&self) -> (vibe_rt::audio::Dest, i32) {
        let (out, vol) = self.sound.unwrap_or((vibe_app::SOUND_AUTO, 100));
        (
            vibe_rt::audio::Dest::from_setting(out),
            vibe_rt::audio::volume_centi_db(vol),
        )
    }

    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Player {
        cx.video_formats(Msg::VideoFormats);
        cx.watch_settings(|s| Msg::Settings(s.clone()));
        let mut canvas = WidgetId::default();
        ui.build(|b| {
            b.canvas(Color::BLACK)
                .fill()
                .focusable()
                .on_event(Msg::Canvas)
                .bind(&mut canvas);
        });
        ui.focus(canvas);
        let mut p = Player {
            dialogs: Dialogs::new(),
            canvas,
            overlay: Overlay::new(),
            title: String::new(),
            pointer: None,
            hide_gen: 0,
            fade_gen: 0,
            fading: false,
            sign_gen: 0,
            cursor_hidden: false,
            unmute: None,
            click: None,
            click_gen: 0,
            resume_after_dialog: false,
            resource: process::take_startup_handle_of_type(obj::RESOURCE),
            cx: cx.clone(),
            zero_copy: None,
            formats: None,
            measure: measure::from_cmdline().map(measure::Measure::new),
            stress: stress::from_cmdline(),
            shared: None,
            threads: Vec::new(),
            current: None,
            previous: VecDeque::new(),
            first: true,
            video_area: None,
            sound: None,
            playing: false,
            base_us: 0,
            started: Instant::now(),
            generation: 0,
            tick_gen: 0,
            duration_us: 0,
            shown_secs: -1,
            stat_shown: 0,
            stat_late: 0,
            stat_draw_us: 0,
            stat_since: Instant::now(),
        };
        if p.resource.is_none() {
            p.title = String::from("Needs the media capability: start Video from the launcher");
        }
        match process::args().nth(1) {
            Some(path) => p.start(ui, String::from(path)),
            None => p.ask(ui),
        }
        if let Some(st) = &mut p.stress {
            ui.after(st.delay_ms(), Msg::Stress);
        }
        p
    }

    fn ask(&mut self, ui: &mut Ui<Msg>) {
        if self.dialogs.is_open() {
            return;
        }
        // The dialog is drawn in the window, over the picture: the display's video plane
        // would cover it. Hide the picture (the buffers stay) and pause until it closes.
        if self.video_area.take().is_some() {
            self.cx.video_hide();
            ui.draw_canvas(self.canvas, |d| d.canvas.clear(Color::BLACK));
        }
        if self.playing {
            self.toggle(ui);
            self.resume_after_dialog = true;
        }
        self.dialogs.file(
            ui,
            FileDialog::open()
                .title("Open a Video")
                .dir("/data/videos")
                .filter("Videos and sound", &["mp4", "m4v", "mov", "wav"]),
            Msg::Opened,
        );
    }

    /// The playback position: the sound being heard when there is sound (interpolated since it
    /// was measured), else the wall clock since play was pressed.
    fn position(&self) -> i64 {
        if let Some(s) = &self.shared
            && let Some((us, at)) = s.state.lock().audio_clock
        {
            let us = if self.playing {
                us + at.elapsed().as_micros() as i64
            } else {
                us
            };
            return if self.duration_us > 0 {
                us.min(self.duration_us)
            } else {
                us
            };
        }
        if self.playing {
            self.base_us + self.started.elapsed().as_micros() as i64
        } else {
            self.base_us
        }
    }

    fn set_paused(&self, paused: bool) {
        if let Some(s) = &self.shared {
            s.state.lock().paused = paused;
            s.notify();
        }
    }

    fn stop_thread(&mut self) {
        if let Some(s) = self.shared.take() {
            s.stop();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }

    fn start(&mut self, ui: &mut Ui<Msg>, path: String) {
        self.stop_thread();
        if self.video_area.take().is_some() {
            self.cx.video_stop();
        }
        self.current = None;
        self.previous.clear();
        self.first = true;
        let Some(res) = self
            .resource
            .as_ref()
            .and_then(|r| r.duplicate(vibe_rt::abi::rights::SAME).ok())
        else {
            self.title = String::from("Needs the media capability: start Video from the launcher");
            self.paint_controls(ui);
            return;
        };
        let shared = Shared::new();
        {
            let mut s = shared.state.lock();
            s.zero_copy = self.zero_copy;
            s.video_formats = self.formats;
            s.measure = self.measure.is_some();
            s.sound = self.sound_state();
        }
        let s2 = shared.clone();
        let p2 = path.clone();
        let wav = path.to_ascii_lowercase().ends_with(".wav");
        let sound_res = if wav {
            None
        } else {
            res.duplicate(vibe_rt::abi::rights::SAME).ok()
        };
        match thread::spawn(move || {
            if wav {
                sound::run_wav(s2, res, p2)
            } else {
                player::run(s2, res, p2)
            }
        }) {
            Ok(t) => self.threads.push(t),
            Err(_) => {
                self.title = String::from("Cannot start the decoder thread");
                self.paint_controls(ui);
                return;
            }
        }
        if let Some(r) = sound_res {
            let (s3, p3) = (shared.clone(), path.clone());
            if let Ok(t) = thread::spawn(move || sound::run_movie(s3, r, p3)) {
                self.threads.push(t);
            }
        }
        println!("video: playing {}", path);
        if let Some(m) = &mut self.measure {
            m.start(&path);
        }
        self.shared = Some(shared);
        self.generation = 0;
        self.base_us = 0;
        self.duration_us = 0;
        self.started = Instant::now();
        self.playing = true;
        self.title = String::from(path.rsplit('/').next().unwrap_or(&path));
        self.poke(ui);
        self.schedule(ui, 30);
    }

    fn schedule(&mut self, ui: &mut Ui<Msg>, ms: u64) {
        self.tick_gen = self.tick_gen.wrapping_add(1);
        ui.after(ms.max(1), Msg::Tick(self.tick_gen));
    }

    fn toggle(&mut self, ui: &mut Ui<Msg>) {
        if self.shared.is_none() {
            return;
        }
        if self.playing {
            self.base_us = self.position();
            self.playing = false;
            self.set_paused(true);
            self.tick_gen = self.tick_gen.wrapping_add(1);
        } else {
            self.set_paused(false);
            if self.base_us >= self.duration_us && self.duration_us > 0 {
                // At the end: play again from the start.
                self.seek_to(ui, 0);
            }
            self.started = Instant::now();
            self.playing = true;
            self.schedule(ui, 1);
        }
        // Paused, the controls stay up; playing, they fade after a while.
        self.poke(ui);
    }

    fn seek_to(&mut self, ui: &mut Ui<Msg>, us: i64) {
        let Some(s) = &self.shared else { return };
        let us = us.clamp(0, self.duration_us.max(0));
        // The Amlogic decoder's flush may write the buffer on screen: hide it until the first
        // picture at the new place.
        if s.state.lock().hide_on_seek && self.video_area.take().is_some() {
            self.cx.video_hide();
        }
        self.generation = s.seek(us);
        self.base_us = us;
        self.started = Instant::now();
        // What is on screen stays until the first picture at the new place replaces it.
        self.first = true;
        self.shown_secs = -1;
        self.schedule(ui, 1);
    }

    /// Seeks by `delta_us` from where playback is, with its sign in the middle.
    fn seek_by(&mut self, ui: &mut Ui<Msg>, delta_us: i64) {
        let p = self.position();
        self.seek_to(ui, p + delta_us);
        let s = delta_us / 1_000_000;
        self.sign(ui, Sign::Text(if s < 0 { alloc::format!("\u{2212}{} s", -s) } else { alloc::format!("+{} s", s) }));
    }

    fn tick(&mut self, ui: &mut Ui<Msg>) {
        let Some(shared) = self.shared.clone() else {
            return;
        };
        let pos = self.position();
        let next_pts;
        let ended;
        let decoded;
        {
            let mut s = shared.state.lock();
            if let Some(e) = s.error.take() {
                drop(s);
                self.title = e;
                self.playing = false;
                self.poke(ui);
                return;
            }
            if let Some(i) = &s.info
                && self.duration_us == 0
            {
                self.duration_us = i.duration_us;
                if !i.description.is_empty() {
                    self.title = alloc::format!("{} \u{2014} {}", self.title, i.description);
                }
                if let Some(m) = &mut self.measure
                    && i.frame_us > 0
                {
                    m.set_frame_us(i.frame_us);
                }
            }
            let new_buffers = core::mem::take(&mut s.new_buffers);
            let g = self.generation;
            let stale: Vec<Frame> = {
                let (keep, stale): (Vec<Frame>, Vec<Frame>) =
                    s.frames.drain(..).partition(|f| f.generation == g);
                s.frames.extend(keep);
                stale
            };
            for f in &stale {
                s.release(f);
            }
            // The newest picture due (the ones before it are late: dropped); after a start or
            // a seek, the first one at once.
            let mut due: Option<Frame> = None;
            // Without sound the clock starts again at the first picture after a start or a
            // seek: that one is shown, whatever came after it (nothing is late yet).
            let restart = self.first && s.clock_from_first && s.audio_clock.is_none();
            while let Some(f) = s.frames.front() {
                if restart {
                    due = s.frames.pop_front();
                    break;
                }
                if f.pts <= pos || (self.first && due.is_none()) {
                    let f = s.frames.pop_front();
                    if let Some(late) = due.replace(f.unwrap()) {
                        s.release(&late);
                        self.stat_late += 1;
                        if let Some(m) = &mut self.measure {
                            m.dropped(late.pts, pos);
                        }
                    }
                } else {
                    break;
                }
            }
            let fresh = due.is_some();
            if let Some(f) = due {
                // (The Amlogic decoder takes a moment to start: from the clock started at the
                // seek or the press of play, its first pictures would be late.)
                let lateness = if self.first { 0 } else { pos - f.pts };
                if restart {
                    self.base_us = f.pts;
                    self.started = Instant::now();
                }
                if let Some(m) = &mut self.measure {
                    m.shown(f.pts, lateness);
                }
                self.first = false;
                let old = self.current.replace(f);
                if self.current.as_ref().is_some_and(|f| f.buffer.is_some()) {
                    self.previous.extend(old.map(|o| (o, Instant::now())));
                } else if let Some(o) = old {
                    s.release(&o);
                }
            }
            while let Some((_, at)) = self.previous.front() {
                if self.previous.len() <= s.held_max && at.elapsed() < Duration::from_millis(HOLD_MS) {
                    break;
                }
                if let Some((p, _)) = self.previous.pop_front() {
                    s.release(&p);
                }
            }
            next_pts = s.frames.front().map(|f| f.pts);
            ended = s.ended && s.frames.is_empty();
            decoded = s.decoded;
            drop(s);
            shared.notify();
            for b in new_buffers {
                self.cx.video_buffer(b.index, b.vmo, b.layout);
            }
            if fresh {
                let t = Instant::now();
                self.draw(ui);
                self.stat_draw_us += t.elapsed().as_micros() as u64;
                self.stat_shown += 1;
            }
        }
        if self.playing && self.stat_since.elapsed() >= Duration::from_secs(5) {
            let n = self.stat_shown.max(1) as u64;
            println!(
                "video: {} pictures shown, {} late, drawing {} us each",
                self.stat_shown,
                self.stat_late,
                self.stat_draw_us / n
            );
            self.stat_shown = 0;
            self.stat_late = 0;
            self.stat_draw_us = 0;
            self.stat_since = Instant::now();
        }
        // The time and the bar move once a second (only drawn while the controls are up).
        let secs = pos / 1_000_000;
        if secs != self.shown_secs {
            self.shown_secs = secs;
            if self.overlay.alpha > 0 {
                self.paint_controls(ui);
            }
        }
        if !self.playing {
            return;
        }
        if ended && pos >= self.current.as_ref().map_or(0, |f| f.pts) {
            // The end: stop on the last picture.
            self.base_us = self.duration_us;
            self.playing = false;
            self.poke(ui);
            if let Some(m) = &mut self.measure
                && m.step != measure::Step::Done
            {
                match m.end(decoded) {
                    measure::Action::Next(f) => self.start(ui, f),
                    _ => ui.after(1000, Msg::Measure(MEASURE_QUIT)),
                }
            }
            return;
        }
        let (now_pos, duration) = (self.position(), self.duration_us);
        if let Some(m) = &mut self.measure {
            match m.due(now_pos, duration) {
                Some(measure::Action::Pause) => {
                    self.toggle(ui);
                    ui.after(1000, Msg::Measure(MEASURE_RESUME));
                    return;
                }
                Some(measure::Action::Seek(us)) => self.seek_to(ui, us),
                _ => {}
            }
        }
        let sound_only = shared.state.lock().info.as_ref().is_some_and(|i| !i.video);
        let wait_ms = match next_pts {
            Some(p) => ((p - self.position()) / 1000).clamp(1, 40) as u64,
            // Sound only: the clock and the bar, a few times a second.
            None if sound_only => 200,
            None => 10,
        };
        self.schedule(ui, wait_ms);
    }

    /// A click on the picture: play/pause, unless a second one follows soon enough, which
    /// makes it a double click (fullscreen). The first one waits, so a double click never
    /// pauses.
    fn clicked(&mut self, ui: &mut Ui<Msg>, pos: Point) {
        let now = self.cx.now_ms();
        match self.click.take() {
            Some((t, p))
                if now.saturating_sub(t) <= DOUBLE_CLICK_MS
                    && (p.x - pos.x).abs() <= DOUBLE_CLICK_PX
                    && (p.y - pos.y).abs() <= DOUBLE_CLICK_PX =>
            {
                self.cx.set_fullscreen(!self.cx.fullscreen());
            }
            _ => {
                self.click = Some((now, pos));
                self.click_gen = self.click_gen.wrapping_add(1);
                ui.after(DOUBLE_CLICK_MS, Msg::Click(self.click_gen));
            }
        }
    }

    /// `videostress`: one random step, then the next one scheduled.
    fn stress_step(&mut self, ui: &mut Ui<Msg>) {
        let now = Instant::now();
        let ready = self.duration_us > 0 && self.shared.is_some();
        let (playing, duration) = (self.playing, self.duration_us);
        let Some(st) = &mut self.stress else { return };
        st.log_due(now, false);
        let delay = st.delay_ms();
        if !ready {
            // Nothing to do before the film's length is known.
            ui.after(delay, Msg::Stress);
            return;
        }
        match st.step(duration, playing, now) {
            stress::Act::Done => {
                st.log_due(now, true);
                println!("video: stress: done, quitting");
                self.cx.quit(0);
                return;
            }
            stress::Act::Toggle => self.toggle(ui),
            stress::Act::Wait => {}
            stress::Act::Seek(us) => {
                if !self.playing {
                    self.toggle(ui);
                }
                self.seek_to(ui, us);
            }
        }
        ui.after(delay, Msg::Stress);
    }

    fn layout(&self, ui: &mut Ui<Msg>) -> Layout {
        let c = ui.rect(self.canvas);
        let theme = ui.theme();
        Layout::new(c.w, c.h, |v| theme.px(v))
    }

    fn view(&self) -> View {
        View {
            playing: self.playing,
            pos_us: self.position(),
            dur_us: self.duration_us,
            title: self.title.clone(),
            muted: self.sound.is_some_and(|(_, v)| v == 0),
            fullscreen: self.cx.fullscreen(),
        }
    }

    /// The controls came into use (a pointer move, a key): up at once, and they fade after a
    /// while if playing (paused, they stay).
    fn poke(&mut self, ui: &mut Ui<Msg>) {
        if self.cursor_hidden {
            self.cursor_hidden = false;
            ui.set_canvas_cursor(self.canvas, CursorShape::Default);
        }
        self.fade_to(ui, 255);
        self.hide_gen = self.hide_gen.wrapping_add(1);
        if self.playing {
            ui.after(HIDE_MS, Msg::Hide(self.hide_gen));
        }
        self.paint_controls(ui);
    }

    fn may_hide(&mut self, ui: &mut Ui<Msg>) {
        let busy = !self.playing
            || self.overlay.scrub.is_some()
            || self.overlay.help
            || self.dialogs.is_open()
            || matches!(self.overlay.hover, Some(h) if h != Hit::Picture);
        if busy {
            return;
        }
        self.fade_to(ui, 0);
    }

    fn fade_to(&mut self, ui: &mut Ui<Msg>, target: u8) {
        self.overlay.target = target;
        if self.overlay.alpha != target && !self.fading {
            self.fading = true;
            self.fade_gen = self.fade_gen.wrapping_add(1);
            ui.after(FADE_STEP_MS, Msg::Fade(self.fade_gen));
        }
    }

    fn fade_step(&mut self, ui: &mut Ui<Msg>) {
        let (a, t) = (self.overlay.alpha, self.overlay.target);
        self.overlay.alpha = if a < t { a.saturating_add(FADE_STEP).min(t) } else { a.saturating_sub(FADE_STEP).max(t) };
        self.paint_controls(ui);
        if self.overlay.alpha != self.overlay.target {
            ui.after(FADE_STEP_MS, Msg::Fade(self.fade_gen));
            return;
        }
        self.fading = false;
        // Faded out in fullscreen: the pointer goes too.
        if self.overlay.alpha == 0 && self.cx.fullscreen() && self.pointer.is_some() {
            self.cursor_hidden = true;
            ui.set_canvas_cursor(self.canvas, CursorShape::Hidden);
        }
    }

    /// Shows `s` in the middle for a moment.
    fn sign(&mut self, ui: &mut Ui<Msg>, s: Sign) {
        self.overlay.sign = Some(s);
        self.sign_gen = self.sign_gen.wrapping_add(1);
        ui.after(SIGN_MS, Msg::SignEnd(self.sign_gen));
        self.paint_controls(ui);
    }

    fn set_volume(&mut self, ui: &mut Ui<Msg>, v: u8) {
        self.cx.set_setting(Setting::Volume(v));
        self.sign(ui, Sign::Text(if v == 0 { String::from("Muted") } else { alloc::format!("Volume {v} %") }));
    }

    fn toggle_mute(&mut self, ui: &mut Ui<Msg>) {
        let Some((_, vol)) = self.sound else { return };
        if vol == 0 {
            let v = self.unmute.take().filter(|&v| v > 0).unwrap_or(50);
            self.set_volume(ui, v);
        } else {
            self.unmute = Some(vol);
            self.set_volume(ui, 0);
        }
    }

    /// Repaints the controls' areas only (over the picture: transparent where the display's
    /// video plane shows, the picture itself otherwise).
    fn paint_controls(&mut self, ui: &mut Ui<Msg>) {
        if self.current.as_ref().is_some_and(|f| f.buffer.is_none()) {
            // Converted pictures: the picture and the controls are drawn together.
            self.draw(ui);
            return;
        }
        let view = self.view();
        let picture = self.video_area.unwrap_or(vibe_gfx::Rect::EMPTY);
        let o = &self.overlay;
        ui.draw_canvas_damage(self.canvas, |d| {
            let size = d.size();
            let l = Layout::new(size.w, size.h, |v| d.px(v));
            let mut region = vibe_gfx::Region::new();
            for r in l.areas() {
                let r = r.intersect(&vibe_gfx::Rect::new(0, 0, size.w, size.h));
                d.canvas.fill_rect_copy(r, Color::BLACK);
                d.canvas.fill_rect_copy(r.intersect(&picture), Color::TRANSPARENT);
                region.add(r);
            }
            overlay::draw(d, o, &view);
            region
        });
    }

    fn draw(&mut self, ui: &mut Ui<Msg>) {
        let view = self.view();
        let Some(f) = &self.current else {
            let o = &self.overlay;
            ui.draw_canvas(self.canvas, |d| {
                d.canvas.clear(Color::BLACK);
                overlay::draw(d, o, &view);
            });
            return;
        };
        let l = f.layout;
        if let Some(index) = f.buffer {
            if self.dialogs.is_open() {
                return; // shown again when the dialog closes
            }
            // Zero copy: the display shows the buffer under the window, scaled into the
            // letterboxed area; the canvas there is transparent (the controls drawn over it),
            // black around it.
            let c = ui.rect(self.canvas);
            let r = fit(l.width, l.height, vibe_gfx::Rect::new(0, 0, c.w, c.h));
            if self.video_area != Some(r) {
                self.video_area = Some(r);
                let o = &self.overlay;
                ui.draw_canvas(self.canvas, |d| {
                    d.canvas.clear(Color::BLACK);
                    d.canvas.fill_rect_copy(r, Color::TRANSPARENT);
                    overlay::draw(d, o, &view);
                });
            }
            let crop = vibe_gfx::Rect::new(0, 0, l.width as i32, l.height as i32);
            self.cx.video_show(index as u8, r, crop);
            return;
        }
        let Some(pic) = I420::from_buffer(&f.data, l.width, l.height, l.stride, l.rows) else {
            return;
        };
        let o = &self.overlay;
        ui.draw_canvas(self.canvas, |d| {
            let size = d.size();
            let area = vibe_gfx::Rect::new(0, 0, size.w, size.h);
            let r = pic.fit(area);
            // Black bars around the picture.
            let bars = [
                vibe_gfx::Rect::new(0, 0, size.w, r.y),
                vibe_gfx::Rect::new(0, r.bottom(), size.w, size.h - r.bottom()),
                vibe_gfx::Rect::new(0, r.y, r.x, r.h),
                vibe_gfx::Rect::new(r.right(), r.y, size.w - r.right(), r.h),
            ];
            for b in bars {
                d.canvas.fill_rect_copy(b, Color::BLACK);
            }
            draw_i420(&mut d.canvas, r, &pic);
            overlay::draw(d, o, &view);
        });
    }

    fn pointer_moved(&mut self, ui: &mut Ui<Msg>, pos: Point) {
        self.pointer = Some(pos);
        let l = self.layout(ui);
        let hit = l.hit(pos);
        if let Some(f) = self.overlay.scrub.as_mut() {
            *f = l.bar_at(pos.x);
        }
        self.overlay.hover = Some(hit);
        self.poke(ui);
    }

    fn pressed(&mut self, ui: &mut Ui<Msg>, pos: Point) {
        let l = self.layout(ui);
        if l.hit(pos) == Hit::Bar && self.duration_us > 0 {
            self.overlay.scrub = Some(l.bar_at(pos.x));
            self.poke(ui);
        }
    }

    fn released(&mut self, ui: &mut Ui<Msg>, pos: Point) {
        if let Some(f) = self.overlay.scrub.take() {
            let us = (f as f64 * self.duration_us as f64) as i64;
            self.seek_to(ui, us);
            self.poke(ui);
            return;
        }
        if self.overlay.help {
            self.overlay.help = false;
            self.paint_controls(ui);
            return;
        }
        match self.layout(ui).hit(pos) {
            Hit::Play => self.toggle(ui),
            Hit::Volume => self.toggle_mute(ui),
            Hit::Open => self.ask(ui),
            Hit::Fullscreen => self.cx.set_fullscreen(!self.cx.fullscreen()),
            Hit::Bar | Hit::Band => {}
            Hit::Picture => self.clicked(ui, pos),
        }
    }

    fn key(&mut self, ui: &mut Ui<Msg>, key: Key, mods: Modifiers) {
        if mods.ctrl || mods.alt || mods.logo {
            if mods.ctrl && matches!(key, Key::Char('o') | Key::Char('O')) {
                self.ask(ui);
            }
            return;
        }
        self.poke(ui);
        let tenth = |n: u32| self.duration_us * n as i64 / 10;
        match key {
            Key::Char(' ') | Key::Char('k') | Key::Char('K') => {
                self.toggle(ui);
                self.sign(ui, if self.playing { Sign::Play } else { Sign::Pause });
            }
            Key::Left => self.seek_by(ui, -5_000_000),
            Key::Right => self.seek_by(ui, 5_000_000),
            Key::Char('j') | Key::Char('J') => self.seek_by(ui, -10_000_000),
            Key::Char('l') | Key::Char('L') => self.seek_by(ui, 10_000_000),
            Key::Home => self.seek_to(ui, 0),
            Key::End => self.seek_to(ui, self.duration_us),
            Key::Char(c @ '0'..='9') => {
                let us = tenth(c as u32 - '0' as u32);
                self.seek_to(ui, us);
            }
            Key::Up | Key::Down => {
                if let Some((_, vol)) = self.sound {
                    let v = if key == Key::Up {
                        (vol + 10).min(100) / 10 * 10
                    } else {
                        vol.saturating_sub(1) / 10 * 10
                    };
                    self.set_volume(ui, v);
                }
            }
            Key::Char('m') | Key::Char('M') => self.toggle_mute(ui),
            Key::Char('o') | Key::Char('O') => {
                if let Some((out, _)) = self.sound {
                    self.cx.set_setting(Setting::SoundOutput((out + 1) % (SOUND_LAST + 1)));
                }
            }
            Key::Char('f') | Key::Char('F') => self.cx.set_fullscreen(!self.cx.fullscreen()),
            // `?` (on most layouts Shift and `/`, which may arrive as `/`).
            Key::Char('?') | Key::Char('/') => {
                self.overlay.help = !self.overlay.help;
                self.paint_controls(ui);
            }
            Key::Escape => {
                if self.overlay.help {
                    self.overlay.help = false;
                    self.paint_controls(ui);
                } else if self.cx.fullscreen() {
                    self.cx.set_fullscreen(false);
                }
            }
            _ => {}
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

impl App for Player {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Tick(g) => {
                if g == self.tick_gen {
                    self.tick(ui);
                }
            }
            Msg::Click(g) => {
                if g == self.click_gen && self.click.take().is_some() {
                    self.toggle(ui);
                }
            }
            Msg::Hide(g) => {
                if g == self.hide_gen {
                    self.may_hide(ui);
                }
            }
            Msg::Fade(g) => {
                if g == self.fade_gen {
                    self.fade_step(ui);
                }
            }
            Msg::SignEnd(g) => {
                if g == self.sign_gen && self.overlay.sign.take().is_some() {
                    self.paint_controls(ui);
                }
            }
            Msg::Opened(Some(p)) => {
                self.resume_after_dialog = false;
                self.start(ui, p);
            }
            Msg::Opened(None) => {
                if core::mem::take(&mut self.resume_after_dialog) && !self.playing {
                    self.toggle(ui);
                }
                self.draw(ui);
            }
            Msg::Dialog(m) => self.dialogs.update(ui, m),
            Msg::Canvas(CanvasEvent::Resized(_)) => {
                self.video_area = None;
                self.draw(ui);
            }
            Msg::VideoFormats(formats) => {
                // The Pi's decoder writes I420; the Amlogic one NV12 (its thread decides).
                let ok = formats & vibe_proto::video_format_bit(vibe_proto::VIDEO_I420) != 0;
                println!(
                    "video: {}",
                    if formats == 0 {
                        "no video plane: pictures are converted and copied"
                    } else if ok {
                        "the display has a video plane: zero copy"
                    } else {
                        "the display has a video plane for NV12"
                    }
                );
                self.zero_copy = Some(ok);
                self.formats = Some(formats);
                if let Some(s) = &self.shared {
                    let mut st = s.state.lock();
                    if st.zero_copy.is_none() {
                        st.zero_copy = Some(ok);
                    }
                    if st.video_formats.is_none() {
                        st.video_formats = Some(formats);
                    }
                    drop(st);
                    s.notify();
                }
            }
            Msg::Stress => self.stress_step(ui),
            Msg::Measure(MEASURE_RESUME) => {
                if self.measure.as_mut().is_some_and(|m| m.resume()) && !self.playing {
                    self.toggle(ui);
                }
            }
            Msg::Measure(_) => {
                println!("video: measure: done, quitting");
                self.cx.quit(0);
            }
            Msg::Canvas(CanvasEvent::PointerMove { pos, .. }) => self.pointer_moved(ui, pos),
            Msg::Canvas(CanvasEvent::PointerDown {
                pos,
                button: MouseButton::Left,
                ..
            }) => self.pressed(ui, pos),
            Msg::Canvas(CanvasEvent::PointerUp {
                pos,
                button: MouseButton::Left,
            }) => self.released(ui, pos),
            Msg::Canvas(CanvasEvent::PointerLeave) => {
                self.pointer = None;
                self.overlay.hover = None;
                if self.overlay.scrub.is_none() {
                    self.paint_controls(ui);
                }
            }
            Msg::Canvas(CanvasEvent::KeyDown { key, mods }) => self.key(ui, key, mods),
            Msg::Canvas(_) => {}
            Msg::Settings(st) => {
                let new = (st.sound_output, st.volume);
                let old = self.sound.replace(new);
                if let Some(o) = old
                    && o.0 != new.0
                {
                    let text = sound_text(new);
                    println!("video: sound: {}", text);
                    self.sign(ui, Sign::Text(alloc::format!("Sound: {text}")));
                } else if old.is_some_and(|o| o.1 != new.1) {
                    self.paint_controls(ui);
                }
                if let Some(s) = &self.shared {
                    s.state.lock().sound = self.sound_state();
                    s.notify();
                }
            }
        }
    }
}

/// "headphone jack" (the output's name).
fn sound_text((out, _): (u8, u8)) -> &'static str {
    match out {
        SOUND_HEADPHONES => "headphone jack",
        SOUND_HDMI => "HDMI",
        SOUND_BLUETOOTH => "Bluetooth",
        SOUND_REMOTE => "remote desktop",
        _ => "automatic",
    }
}

/// The largest `w x h` rectangle centred in `area`, keeping the picture's shape (even sizes).
fn fit(w: u32, h: u32, area: vibe_gfx::Rect) -> vibe_gfx::Rect {
    if w == 0 || h == 0 || area.w <= 0 || area.h <= 0 {
        return area;
    }
    let (aw, ah) = (area.w as i64, area.h as i64);
    let (mut fw, mut fh) = (aw, aw * h as i64 / w as i64);
    if fh > ah {
        fh = ah;
        fw = ah * w as i64 / h as i64;
    }
    let (fw, fh) = ((fw as i32) & !1, (fh as i32) & !1);
    vibe_gfx::Rect::new(
        area.x + (area.w - fw) / 2,
        area.y + (area.h - fh) / 2,
        fw,
        fh,
    )
}

fn main() -> i32 {
    let args: Vec<String> = process::args().skip(1).map(String::from).collect();
    if args.first().map(String::as_str) == Some("--bench") {
        return bench(args.get(1).map_or("/data/videos/test.mp4", String::as_str));
    }
    vibe_app::run(
        WindowOptions::new("Video", 960, 540)
            .min_size(480, 270)
            .app("Video", Icon::Play),
        Player::new,
    )
}

/// `--bench FILE`: decodes every picture as fast as possible; logs the rate.
fn bench(path: &str) -> i32 {
    let Some(res) = process::take_startup_handle_of_type(obj::RESOURCE) else {
        println!("video: no resource handle (start it from the launcher: it needs `media`)");
        return 2;
    };
    let shared = Shared::new();
    {
        let mut s = shared.state.lock();
        s.zero_copy = Some(false);
        s.video_formats = Some(0);
    }
    let s2 = shared.clone();
    let path = String::from(path);
    let _t = thread::spawn(move || player::run(s2, res, path));
    let start = Instant::now();
    let mut n = 0u64;
    loop {
        let mut s = shared.state.lock();
        if let Some(e) = s.error.take() {
            println!("video: bench failed: {}", e);
            return 1;
        }
        n += s.frames.drain(..).count() as u64;
        let done = s.ended && s.frames.is_empty();
        drop(s);
        shared.notify();
        if done || start.elapsed() > Duration::from_secs(120) {
            break;
        }
        vibe_rt::time::sleep(Duration::from_millis(2));
    }
    shared.stop();
    let ms = start.elapsed().as_millis().max(1);
    println!(
        "video: bench: {} pictures in {} ms: {} per second",
        n,
        ms,
        n as u128 * 1000 / ms
    );
    0
}
