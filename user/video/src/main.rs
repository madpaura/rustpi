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
//! letterboxed. Where the display has a video plane (the Raspberry Pi's HVS) the picture never
//! touches the CPU: the decoder writes it into shared memory and the compositor has the display
//! scale and convert it under a transparent hole in the window. Elsewhere it is converted from
//! I420 into the canvas. A click or Space plays/pauses, left/right seek 10 s; a double click or
//! F fills the screen (the controls hide), Escape comes back. The folder button opens another
//! file: the picture pauses and hides while the dialog is up (on a video plane it would cover
//! the dialog, which is drawn in the window).
//!
//! Sound ([`sound`]: the movie's AAC track, or a WAV file) follows the desktop's sound settings
//! (Settings -> Sound), live: O cycles the output (automatic, headphone jack, HDMI) and up/down
//! change the volume in 10 % steps, for the whole desktop. The window's clock is the sound's;
//! without sound output nothing is decoded for it and the clock is the monotonic one.
//!
//! `videomeasure` on the kernel command line runs [`measure`]'s script on the film (the bench).

#![no_std]
#![no_main]

extern crate alloc;

mod decoder;
mod gpumem;
mod hw;
mod measure;
mod player;
mod sound;
mod stress;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog};
use vibe_app::{Context, SOUND_HDMI, SOUND_HEADPHONES, Setting, Settings, WindowOptions};
use vibe_gfx::yuv::{I420, draw_i420};
use vibe_rt::abi::obj;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Handle, println, process, thread};
use vibe_ui::*;

use player::{Frame, Shared};

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Tick(u32),
    /// The double-click interval after a click ended with no second one (its generation).
    Click(u32),
    PlayPause,
    Seek(f32),
    Open,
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

/// `Msg::Measure` steps.
const MEASURE_RESUME: u32 = 1;
const MEASURE_QUIT: u32 = 2;

/// Two clicks on the picture within this time and distance are a double click.
const DOUBLE_CLICK_MS: u64 = 400;
const DOUBLE_CLICK_PX: i32 = 8;

struct Player {
    dialogs: Dialogs<Msg>,
    canvas: WidgetId,
    /// The row of controls (hidden while fullscreen).
    controls: WidgetId,
    /// A click on the picture waiting to see whether a second one makes it a double click:
    /// when and where, and its generation.
    click: Option<(u64, Point)>,
    click_gen: u32,
    /// Playback was paused for the open dialog: it resumes if the dialog is cancelled.
    resume_after_dialog: bool,
    play: WidgetId,
    pause: WidgetId,
    time: WidgetId,
    seek: WidgetId,
    status: WidgetId,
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
    /// The picture on screen, and (zero copy) the one before it: its buffer may still be read
    /// until the display takes the new one.
    current: Option<Frame>,
    previous: Option<Frame>,
    /// Show the next picture at once (a start, a seek).
    first: bool,
    /// The desktop's sound output and volume (`None` until the compositor reports them);
    /// O and the Up/Down keys change them for the whole desktop, as Settings -> Sound does.
    sound: Option<(u8, u8)>,
    /// Zero copy: the window area the picture was last shown in.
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

fn fmt_time(us: i64) -> String {
    let s = (us.max(0) / 1_000_000) as u64;
    if s >= 3600 {
        alloc::format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        alloc::format!("{}:{:02}", s / 60, s % 60)
    }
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
        let mut ids = [WidgetId::default(); 7];
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.canvas(Color::BLACK)
                    .fill()
                    .focusable()
                    .on_event(Msg::Canvas)
                    .bind(&mut ids[0]);
                b.row()
                    .spacing(10)
                    .insets(Insets::new(12, 8, 12, 8))
                    .align_items(Align::Center)
                    .bind(&mut ids[6])
                    .children(|b| {
                        b.icon_button(Icon::Play)
                            .on_click(Msg::PlayPause)
                            .bind(&mut ids[1]);
                        b.icon_button(Icon::Pause)
                            .on_click(Msg::PlayPause)
                            .visible(false)
                            .bind(&mut ids[5]);
                        b.label("0:00").small().bind(&mut ids[2]);
                        b.slider(0.0, 1.0, 0.0)
                            .fill()
                            .on_change(Msg::Seek)
                            .bind(&mut ids[3]);
                        b.label("").small().dim().bind(&mut ids[4]);
                        b.icon_button(Icon::Folder).on_click(Msg::Open);
                    });
            });
        });
        let mut p = Player {
            dialogs: Dialogs::new(),
            canvas: ids[0],
            controls: ids[6],
            click: None,
            click_gen: 0,
            resume_after_dialog: false,
            play: ids[1],
            pause: ids[5],
            time: ids[2],
            seek: ids[3],
            status: ids[4],
            resource: process::take_startup_handle_of_type(obj::RESOURCE),
            cx: cx.clone(),
            zero_copy: None,
            formats: None,
            measure: measure::from_cmdline().map(measure::Measure::new),
            stress: stress::from_cmdline(),
            shared: None,
            threads: Vec::new(),
            current: None,
            previous: None,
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
            ui.set_text(
                p.status,
                "Needs the media capability: start Video from the launcher",
            );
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
        self.previous = None;
        self.first = true;
        let Some(res) = self
            .resource
            .as_ref()
            .and_then(|r| r.duplicate(vibe_rt::abi::rights::SAME).ok())
        else {
            ui.set_text(
                self.status,
                "Needs the media capability: start Video from the launcher",
            );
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
                ui.set_text(self.status, "Cannot start the decoder thread");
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
        ui.set_text(self.status, path.rsplit('/').next().unwrap_or(&path));
        self.set_play_icon(ui);
        self.schedule(ui, 30);
    }

    fn set_play_icon(&mut self, ui: &mut Ui<Msg>) {
        ui.set_visible(self.play, !self.playing);
        ui.set_visible(self.pause, self.playing);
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
        self.set_play_icon(ui);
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
        self.schedule(ui, 1);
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
                ui.set_text(self.status, &e);
                self.playing = false;
                self.set_play_icon(ui);
                return;
            }
            if let Some(i) = &s.info
                && self.duration_us == 0
            {
                self.duration_us = i.duration_us;
                let d = i.description.clone();
                ui.set_text(self.status, &d);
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
                if let Some(p) = self.previous.take() {
                    s.release(&p);
                }
                let old = self.current.replace(f);
                if self.current.as_ref().is_some_and(|f| f.buffer.is_some()) {
                    self.previous = old;
                } else if let Some(o) = old {
                    s.release(&o);
                }
            }
            next_pts = s.frames.front().map(|f| f.pts);
            ended = s.ended && s.frames.is_empty();
            decoded = s.decoded;
            drop(s);
            shared.notify();
            for b in new_buffers {
                self.cx
                    .video_buffer_format(b.index, b.vmo, b.layout, b.format);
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
        let secs = pos / 1_000_000;
        if secs != self.shown_secs {
            self.shown_secs = secs;
            let t = alloc::format!("{} / {}", fmt_time(pos), fmt_time(self.duration_us));
            ui.set_text(self.time, &t);
            if self.duration_us > 0 {
                ui.set_value(
                    self.seek,
                    (pos as f32 / self.duration_us as f32).clamp(0.0, 1.0),
                );
            }
        }
        if !self.playing {
            return;
        }
        if ended && pos >= self.current.as_ref().map_or(0, |f| f.pts) {
            // The end: stop on the last picture.
            self.base_us = self.duration_us;
            self.playing = false;
            self.set_play_icon(ui);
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
            // Sound only: the clock and the slider, a few times a second.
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

    fn draw(&mut self, ui: &mut Ui<Msg>) {
        let Some(f) = &self.current else { return };
        let l = f.layout;
        if let Some(index) = f.buffer {
            if self.dialogs.is_open() {
                return; // shown again when the dialog closes
            }
            // Zero copy: the display shows the buffer under the window, scaled into the
            // letterboxed area; the canvas around it is black.
            let c = ui.rect(self.canvas);
            let r = fit(l.width, l.height, c);
            if self.video_area != Some(r) {
                ui.draw_canvas(self.canvas, |d| d.canvas.clear(Color::BLACK));
                self.video_area = Some(r);
            }
            let crop = vibe_gfx::Rect::new(0, 0, l.width as i32, l.height as i32);
            self.cx.video_show(index as u8, r, crop);
            return;
        }
        let Some(pic) = I420::from_buffer(&f.data, l.width, l.height, l.stride, l.rows) else {
            return;
        };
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
        });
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
            Msg::PlayPause => self.toggle(ui),
            Msg::Seek(v) => {
                let us = (v as f64 * self.duration_us as f64) as i64;
                self.seek_to(ui, us);
            }
            Msg::Click(g) => {
                if g == self.click_gen && self.click.take().is_some() {
                    self.toggle(ui);
                }
            }
            Msg::Open => self.ask(ui),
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
                ui.set_visible(self.controls, !self.cx.fullscreen());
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
            Msg::Canvas(CanvasEvent::PointerUp {
                pos,
                button: MouseButton::Left,
            }) => self.clicked(ui, pos),
            Msg::Canvas(CanvasEvent::KeyDown { key, .. }) => match key {
                Key::Char(' ') => self.toggle(ui),
                Key::Char('f') | Key::Char('F') => self.cx.set_fullscreen(!self.cx.fullscreen()),
                Key::Escape if self.cx.fullscreen() => self.cx.set_fullscreen(false),
                Key::Char('o') | Key::Char('O') => {
                    if let Some((out, _)) = self.sound {
                        self.cx.set_setting(Setting::SoundOutput((out + 1) % 3));
                    }
                }
                Key::Up | Key::Down => {
                    if let Some((_, vol)) = self.sound {
                        let v = if key == Key::Up {
                            (vol + 10).min(100) / 10 * 10
                        } else {
                            vol.saturating_sub(1) / 10 * 10
                        };
                        self.cx.set_setting(Setting::Volume(v));
                    }
                }
                Key::Left => {
                    let p = self.position();
                    self.seek_to(ui, p - 10_000_000);
                }
                Key::Right => {
                    let p = self.position();
                    self.seek_to(ui, p + 10_000_000);
                }
                _ => {}
            },
            Msg::Canvas(_) => {}
            Msg::Settings(st) => {
                let new = (st.sound_output, st.volume);
                let old = self.sound.replace(new);
                if old.is_some_and(|o| o != new) {
                    let text = sound_text(new);
                    println!("video: sound: {}", text);
                    ui.set_text(self.status, &alloc::format!("Sound: {text}"));
                }
                if let Some(s) = &self.shared {
                    s.state.lock().sound = self.sound_state();
                    s.notify();
                }
            }
        }
    }
}

/// "headphone jack, 70 %".
fn sound_text((out, vol): (u8, u8)) -> String {
    let name = match out {
        SOUND_HEADPHONES => "headphone jack",
        SOUND_HDMI => "HDMI",
        _ => "automatic (HDMI if the monitor takes sound)",
    };
    if vol == 0 {
        alloc::format!("{name}, muted")
    } else {
        alloc::format!("{name}, {vol} %")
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
        WindowOptions::new("Video", 960, 600)
            .min_size(480, 320)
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
