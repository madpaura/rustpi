//! video: plays H.264 MP4 files on the Raspberry Pi's hardware decoder (the launcher's "Video";
//! it needs the `media` capability).
//!
//! `video [FILE]` opens a window and plays FILE (else asks for one); `video --bench FILE`
//! decodes the whole file as fast as the decoder goes and logs the rate.
//!
//! A decode thread ([`player`]) keeps a few pictures ahead; the window shows the one due at the
//! playback clock (a timer set for the next picture's time: no polling while paused), converted
//! from I420 straight into the canvas and letterboxed. Space plays/pauses, left/right seek 10 s.

#![no_std]
#![no_main]

extern crate alloc;

mod decoder;
mod player;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog};
use vibe_app::{Context, WindowOptions};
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
    PlayPause,
    Seek(f32),
    Open,
    Opened(Option<String>),
    Dialog(DialogMsg),
    Canvas(CanvasEvent),
}

impl From<DialogMsg> for Msg {
    fn from(m: DialogMsg) -> Msg {
        Msg::Dialog(m)
    }
}

struct Player {
    dialogs: Dialogs<Msg>,
    canvas: WidgetId,
    play: WidgetId,
    pause: WidgetId,
    time: WidgetId,
    seek: WidgetId,
    status: WidgetId,
    resource: Option<Handle>,
    shared: Option<Arc<Shared>>,
    /// The picture on screen.
    current: Option<Frame>,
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
    fn new(ui: &mut Ui<Msg>, _cx: &Context<Msg>) -> Player {
        let mut ids = [WidgetId::default(); 6];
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
            play: ids[1],
            pause: ids[5],
            time: ids[2],
            seek: ids[3],
            status: ids[4],
            resource: process::take_startup_handle_of_type(obj::RESOURCE),
            shared: None,
            current: None,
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
        p
    }

    fn ask(&mut self, ui: &mut Ui<Msg>) {
        self.dialogs.file(
            ui,
            FileDialog::open()
                .title("Open a Video")
                .dir("/data/videos")
                .filter("Videos", &["mp4", "m4v", "mov"]),
            Msg::Opened,
        );
    }

    fn position(&self) -> i64 {
        if self.playing {
            self.base_us + self.started.elapsed().as_micros() as i64
        } else {
            self.base_us
        }
    }

    fn start(&mut self, ui: &mut Ui<Msg>, path: String) {
        if let Some(s) = self.shared.take() {
            s.stop();
        }
        self.current = None;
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
        let s2 = shared.clone();
        let p2 = path.clone();
        if thread::spawn(move || player::run(s2, res, p2)).is_err() {
            ui.set_text(self.status, "Cannot start the decoder thread");
            return;
        }
        println!("video: playing {}", path);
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
            self.tick_gen = self.tick_gen.wrapping_add(1);
        } else {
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
        self.generation = s.seek(us);
        self.base_us = us;
        self.started = Instant::now();
        self.current = None;
        self.schedule(ui, 1);
    }

    fn tick(&mut self, ui: &mut Ui<Msg>) {
        let Some(shared) = self.shared.clone() else {
            return;
        };
        let pos = self.position();
        let next_pts;
        let ended;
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
            }
            let g = self.generation;
            s.frames.retain(|f| f.generation == g);
            // The newest picture due (the ones before it are late: dropped); with nothing on
            // screen yet (a start, a seek), the first one at once.
            let mut due = None;
            let mut popped = 0;
            while let Some(f) = s.frames.front() {
                if f.pts <= pos || (self.current.is_none() && due.is_none()) {
                    due = s.frames.pop_front();
                    popped += 1;
                } else {
                    break;
                }
            }
            if popped > 1 {
                self.stat_late += popped - 1;
            }
            let fresh = due.is_some();
            if let Some(f) = due {
                self.current = Some(f);
            }
            next_pts = s.frames.front().map(|f| f.pts);
            ended = s.ended && s.frames.is_empty();
            drop(s);
            shared.cv.notify_all();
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
            return;
        }
        let wait_ms = match next_pts {
            Some(p) => ((p - self.position()) / 1000).clamp(1, 40) as u64,
            None => 10,
        };
        self.schedule(ui, wait_ms);
    }

    fn draw(&mut self, ui: &mut Ui<Msg>) {
        let Some(f) = &self.current else { return };
        let l = f.layout;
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
            Msg::Open => self.ask(ui),
            Msg::Opened(Some(p)) => self.start(ui, p),
            Msg::Opened(None) => {}
            Msg::Dialog(m) => self.dialogs.update(ui, m),
            Msg::Canvas(CanvasEvent::Resized(_)) => self.draw(ui),
            Msg::Canvas(CanvasEvent::PointerUp { .. }) => self.toggle(ui),
            Msg::Canvas(CanvasEvent::KeyDown { key, .. }) => match key {
                Key::Char(' ') => self.toggle(ui),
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
        }
    }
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
        shared.cv.notify_all();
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
