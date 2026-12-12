//! The window: every camera in a grid of tiles (each its low-resolution stream on a display
//! plane of its own: one video slot per camera), or one camera enlarged (tile or full quality);
//! a toolbar (view, quality, status, Find, Add, Remove) and the Add camera form. Passwords go
//! straight from the form's password field into the secret store and the field is wiped; they
//! never reach the config file or the log.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use cctv::config::{self, Camera};
use cctv::discovery::Found;
use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog, MessageBox};
use vibe_app::{Context, WindowOptions};
use vibe_gfx::{Point, Rect};
use vibe_rt::abi::{obj, signals};
use vibe_rt::channel::Channel;
use vibe_rt::secret::SecretKeeper;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Handle, process, thread};
use vibe_ui::*;

use crate::finder::{self, Search};
use crate::panel;
use crate::ptz::{self, Caps, Cmd, Motion, Ptz};
use cctv::prefs::{self, Prefs};
use vibe_rt::sync::Mutex;
use crate::stream::{self, Shared, Status};

/// How long a replaced picture's buffer stays out of the decoder's hands (the display may still
/// be scanning it out: see the Video app), and how many are kept at most.
const HOLD_MS: u64 = 120;
const HELD_MAX: usize = 3;
/// Between tiles, logical pixels.
const GAP: i32 = 4;

/// Badge probes' answers: (camera id, what it offers; `None`: unreachable for now).
type CapsIn = Arc<Mutex<Vec<(u32, Option<Caps>)>>>;

/// A tile as drawn: cell, picture, name, state text, selected, (badges, motion).
type Tile = (Rect, Option<Rect>, String, String, bool, (Vec<String>, bool));

const HELP_GRID: &[(&str, &str)] = &[
    ("Arrows", "select a camera"),
    ("Enter, 1-9", "enlarge it"),
    ("C", "snapshot of the selected camera"),
    ("E", "edit the selected camera"),
    ("F", "fullscreen"),
    ("Delete", "remove the selected camera"),
    ("?", "this help"),
];

const HELP_ONE: &[(&str, &str)] = &[
    ("Arrows", "turn the camera (held)"),
    ("Right-click", "turn towards that point"),
    ("Space", "stop"),
    ("1-9", "go to preset"),
    ("S", "save the position as a preset"),
    ("+  -", "faster, slower"),
    ("Wheel, Z X 0", "zoom in, out, back (drag to look around)"),
    ("C   M", "snapshot, sound"),
    ("P", "show or hide the pan/tilt panel"),
    ("N  B", "next, previous camera"),
    ("G, Escape", "all cameras"),
    ("F", "fullscreen"),
    ("?", "this help"),
];

#[derive(Clone)]
pub enum Msg {
    Wake,
    Found,
    Grid,
    Pick(usize),
    Quality(usize),
    Find,
    Add,
    Remove,
    RemoveAnswer(Option<usize>),
    Save,
    Cancel,
    Backup,
    BackupPath(Option<String>),
    Restore,
    RestorePath(Option<String>),
    PassOk,
    PassCancel,
    PtzWake,
    Preset(usize),
    CapsWake,
    MotionWake,
    Note,
    Snapshot,
    Sound,
    Panel,
    Edit,
    Kiosk,
    NameOk,
    NameCancel,
    Settings(vibe_app::Settings),
    Dialog(DialogMsg),
    Canvas(CanvasEvent),
    VideoSupport(bool),
    Tick,
}

impl From<DialogMsg> for Msg {
    fn from(m: DialogMsg) -> Msg {
        Msg::Dialog(m)
    }
}

/// What the passphrase card is for.
enum Pass {
    /// Sealing a backup into this file.
    Backup(String),
    /// Opening this backup file's bytes.
    Restore(String, Vec<u8>),
}

/// One camera being shown, in video slot `slot` with buffers `base..base + POOL`.
struct Feed {
    cam: usize,
    name: String,
    slot: u8,
    base: u8,
    shared: Arc<Shared>,
    thread: Option<thread::JoinHandle<()>>,
    wake: Channel,
    watch: Option<vibe_app::SourceId>,
    generation: u32,
    current: Option<usize>,
    previous: VecDeque<(usize, Instant)>,
    size: Option<(u32, u32)>,
    status: Status,
    /// The decoder's buffers (a duplicate handle each, to register them again) and layout.
    bufs: Vec<(u8, Handle, vibe_app::VideoLayout)>,
    /// Rows the display reads: every `skip`th (see [`App::skip_for`]); the buffers are
    /// registered for that.
    skip: u32,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.shared.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
struct Ids {
    cams: WidgetId,
    quality: WidgetId,
    status: WidgetId,
    remove: WidgetId,
    canvas: WidgetId,
    form: WidgetId,
    found: WidgetId,
    name: WidgetId,
    host: WidgetId,
    user: WidgetId,
    password: WidgetId,
    error: WidgetId,
    pass_card: WidgetId,
    pass_title: WidgetId,
    pass_text: WidgetId,
    pass1: WidgetId,
    pass2: WidgetId,
    pass2_label: WidgetId,
    pass_error: WidgetId,
    presets: WidgetId,
    form_title: WidgetId,
    sound: WidgetId,
    name_card: WidgetId,
    name_field: WidgetId,
    panel: WidgetId,
}

pub struct App {
    cx: Context<Msg>,
    ids: Ids,
    cams: Vec<Camera>,
    /// `None`: all cameras in a grid; else that camera enlarged.
    view: Option<usize>,
    main: bool,
    keeper: Option<SecretKeeper>,
    media: Option<Handle>,
    zero_copy: Option<bool>,
    feeds: Vec<Feed>,
    search: Option<(Arc<Search>, Channel, vibe_app::SourceId)>,
    found: Vec<Found>,
    form_open: bool,
    /// The last press on the picture (time, place): a second one soon after toggles
    /// fullscreen.
    last_press: Option<(u64, Point)>,
    /// Why the tile stream plays although full quality was asked for (shown with the status).
    fallback: Option<String>,
    /// What the canvas was last drawn for (tiles, labels, the selection): drawn again on a
    /// change.
    drawn: Option<Vec<(Rect, String, bool)>>,
    /// The grid's selected camera (framed): Remove acts on it, Enter or a double click
    /// enlarges it.
    selected: Option<usize>,
    dialogs: Dialogs<Msg>,
    pass: Option<Pass>,
    /// Pan/tilt of the enlarged camera.
    ptz: Option<PtzRun>,
    /// A move is held (an arrow button or key): released, it stops.
    ptz_held: bool,
    /// The held direction (its panel button shows pressed).
    held: Option<(f32, f32)>,
    /// Pan/tilt speed, percent.
    speed: u32,
    panel_shown: bool,
    /// Where the panel was dragged to (canvas coordinates); `None`: its default place.
    panel_at: Option<Point>,
    /// The panel is being dragged: the press's offset in it.
    panel_drag: Option<Point>,
    /// The preset waiting for a second click to be removed.
    confirm: Option<usize>,
    /// A preset is being saved or removed.
    ptz_busy: bool,
    help: bool,
    /// What each camera offers (by id), found once per run.
    caps: Vec<(u32, Caps)>,
    probing: Vec<u32>,
    caps_in: CapsIn,
    caps_wake: Option<(Channel, Channel)>,
    /// Digital zoom of the enlarged camera (1..=4) and the picture point at the centre of
    /// what is shown (fractions).
    zoom: f32,
    zoom_c: (f32, f32),
    /// Dragging the zoomed picture: where it began and the centre then.
    pan_drag: Option<(Point, (f32, f32))>,
    /// Sound of the enlarged camera, and the desktop's output and volume.
    sound_on: bool,
    desk_sound: (u8, u8),
    kiosk: bool,
    prefs_dirty: bool,
    /// The camera the form edits (`None`: adds one).
    editing: Option<usize>,
    naming: bool,
    /// Cameras seeing motion, and since when.
    motion: Vec<(u32, Instant)>,
    motion_in: Arc<Mutex<Vec<(u32, bool)>>>,
    motion_wake: Option<(Channel, Channel)>,
    watchers: Vec<Arc<Motion>>,
    /// Messages from background work (snapshots), for the status line.
    notes: Arc<Mutex<Vec<String>>>,
    notes_wake: Option<(Channel, Channel)>,
    /// Seconds of the 1 s tick, for slower periodic work.
    ticks: u32,
}

/// The pan/tilt worker of the enlarged camera.
struct PtzRun {
    p: Arc<Ptz>,
    wake: Channel,
    watch: Option<vibe_app::SourceId>,
    thread: Option<thread::JoinHandle<()>>,
    ready: bool,
    presets: Vec<cctv::onvif::Preset>,
    error: Option<String>,
}

impl Drop for PtzRun {
    fn drop(&mut self) {
        self.p.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}


fn load() -> Vec<Camera> {
    match vibe_rt::fs::read(config::PATH) {
        Ok(b) => {
            let (cams, problems) = config::parse(core::str::from_utf8(&b).unwrap_or(""));
            for p in problems {
                vibe_rt::println!("cctv: {}: line {}: {}", config::PATH, p.line, p.what);
            }
            cams
        }
        Err(_) => Vec::new(),
    }
}

fn save(cams: &[Camera]) -> Result<(), vibe_rt::Error> {
    let _ = vibe_rt::fs::create_dir_all("/data/etc");
    let tmp = alloc::format!("{}.new", config::PATH);
    vibe_rt::fs::write(&tmp, config::write(cams).as_bytes())?;
    vibe_rt::fs::rename(&tmp, config::PATH)
}

/// The largest `w x h` rectangle centred in `area` (even sizes, as I420 wants).
fn fit(w: u32, h: u32, area: Rect) -> Rect {
    if w == 0 || h == 0 || area.is_empty() {
        return area;
    }
    let (aw, ah) = (area.w as i64, area.h as i64);
    let (mut fw, mut fh) = (aw, aw * h as i64 / w as i64);
    if fh > ah {
        fh = ah;
        fw = ah * w as i64 / h as i64;
    }
    let (fw, fh) = ((fw as i32) & !1, (fh as i32) & !1);
    Rect::new(area.x + (area.w - fw) / 2, area.y + (area.h - fh) / 2, fw, fh)
}

/// `layout` read every `skip`th row: the pitches multiplied, the height divided (even).
fn skipped(layout: vibe_app::VideoLayout, skip: u32) -> vibe_app::VideoLayout {
    let mut l = layout;
    l.height = (layout.height / skip) & !1;
    for p in &mut l.pitches {
        *p *= skip;
    }
    l
}

/// `n` cells filling `w x h`, a near-square grid, `gap` apart.
fn cells(n: usize, w: i32, h: i32, gap: i32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let cols = (1..=n).find(|c| c * c >= n).unwrap_or(1) as i32;
    let rows = (n as i32 + cols - 1) / cols;
    let cw = (w - gap * (cols - 1)) / cols;
    let ch = (h - gap * (rows - 1)) / rows;
    (0..n as i32).map(|k| Rect::new((k % cols) * (cw + gap), (k / cols) * (ch + gap), cw.max(1), ch.max(1))).collect()
}

pub fn run() -> i32 {
    vibe_app::run(WindowOptions::new("CCTV", 960, 600).min_size(480, 320).app("CCTV", Icon::Eye), App::new)
}

fn status_text(name: &str, st: &Status) -> String {
    match st {
        Status::Connecting => alloc::format!("{name}: connecting\u{2026}"),
        Status::Playing(w, h) => alloc::format!("{name}: {w}\u{d7}{h}"),
        Status::Retrying(why) => alloc::format!("{name}: {why} \u{2014} trying again"),
        Status::Failed(why) => alloc::format!("{name}: {why}"),
        Status::TooLarge(w, h) => alloc::format!("{name}: {w}\u{d7}{h} is too large for the decoder"),
    }
}

impl App {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> App {
        // The store's handle first (it is recognised by its right), then the media one.
        let keeper = SecretKeeper::from_startup();
        let media = process::take_startup_handle_of_type(obj::RESOURCE);
        cx.video_query(Msg::VideoSupport);
        let cams = load();
        let mut ids = Ids::default();
        ui.build(|b| {
            b.column().fill().spacing(0).children(|b| {
                b.row().padding(8).spacing(6).align_items(Align::Center).children(|b| {
                    b.icon_button(Icon::Grid).tooltip("All cameras (Escape)").on_click(Msg::Grid);
                    b.dropdown(&["All cameras"], 0).min_width(160).tooltip("Show one camera").on_select(Msg::Pick).bind(&mut ids.cams);
                    b.segmented(&["SD", "HD"], 0)
                        .tooltip("Quality of the enlarged camera: SD its small stream, HD its full one")
                        .on_select(Msg::Quality)
                        .bind(&mut ids.quality);
                    b.dropdown(&["Presets"], 0)
                        .tooltip("Turn the camera to a saved position")
                        .visible(false)
                        .on_select(Msg::Preset)
                        .bind(&mut ids.presets);
                    b.label("").dim().fill().bind(&mut ids.status);
                    b.icon_button(Icon::Menu)
                        .tooltip("Show or hide the pan/tilt panel (P)")
                        .enabled(false)
                        .on_click(Msg::Panel)
                        .bind(&mut ids.panel);
                    b.icon_button(Icon::Image).tooltip("Snapshot of the enlarged or selected camera (C)").on_click(Msg::Snapshot);
                    ids.sound = b.row().children(|b| {
                        b.icon_button(Icon::VolumeMute).tooltip("Sound of the enlarged camera: off (M)").on_click(Msg::Sound);
                    });
                    b.icon_button(Icon::Search).tooltip("Find cameras on the network").on_click(Msg::Find);
                    b.icon_button(Icon::Plus).tooltip("Add a camera").on_click(Msg::Add);
                    b.icon_button(Icon::Edit).tooltip("Edit the selected camera (E)").on_click(Msg::Edit);
                    b.icon_button(Icon::Trash).tooltip("Remove the selected camera").enabled(false).on_click(Msg::Remove).bind(&mut ids.remove);
                    b.icon_button(Icon::Download).tooltip("Back up cameras and passwords to a file").on_click(Msg::Backup);
                    b.icon_button(Icon::Upload).tooltip("Restore cameras from a backup file").on_click(Msg::Restore);
                    b.icon_button(Icon::Home)
                        .tooltip("Kiosk mode: start with the desktop, fullscreen on all cameras (on or off)")
                        .on_click(Msg::Kiosk);
                });
                b.stack().fill().children(|b| {
                    b.canvas(Color::BLACK).fill().focusable().on_event(Msg::Canvas).bind(&mut ids.canvas);
                    ids.form = b.column().fill().align_items(Align::Center).padding(24).visible(false).children(|b| {
                        b.card().spacing(8).width(440).children(|b| {
                            b.heading("Add a camera").bind(&mut ids.form_title);
                            b.caption("").wrap().bind(&mut ids.found);
                            b.label("Name");
                            b.text_field("").placeholder("Porch").bind(&mut ids.name);
                            b.label("Address");
                            b.text_field("").placeholder("192.168.1.20").bind(&mut ids.host);
                            b.label("User");
                            b.text_field("").placeholder("the camera account's user name").bind(&mut ids.user);
                            b.label("Password");
                            b.text_field("").password().on_submit(Msg::Save).bind(&mut ids.password);
                            b.caption(
                                "Tapo cameras: the Camera Account from the Tapo app (Advanced Settings). The password is kept in the protected secret store.",
                            )
                            .wrap();
                            b.label("").tone(Tone::Danger).wrap().bind(&mut ids.error);
                            b.row().spacing(8).justify(Justify::End).children(|b| {
                                b.button("Cancel").cancel_button().on_click(Msg::Cancel);
                                b.button("Save").primary().default_button().on_click(Msg::Save);
                            });
                        });
                    });
                    ids.pass_card = b.column().fill().align_items(Align::Center).padding(24).visible(false).children(|b| {
                        b.card().spacing(8).width(440).children(|b| {
                            b.heading("").bind(&mut ids.pass_title);
                            b.caption("").wrap().bind(&mut ids.pass_text);
                            b.label("Passphrase");
                            b.text_field("").password().on_submit(Msg::PassOk).bind(&mut ids.pass1);
                            b.label("Passphrase again").bind(&mut ids.pass2_label);
                            b.text_field("").password().on_submit(Msg::PassOk).bind(&mut ids.pass2);
                            b.label("").tone(Tone::Danger).wrap().bind(&mut ids.pass_error);
                            b.row().spacing(8).justify(Justify::End).children(|b| {
                                b.button("Cancel").cancel_button().on_click(Msg::PassCancel);
                                b.button("OK").primary().default_button().on_click(Msg::PassOk);
                            });
                        });
                    });
                    // Naming a preset: a small card over the picture (opaque: the video goes
                    // on playing around it).
                    ids.name_card = b.column().fill().align_items(Align::Center).padding(24).visible(false).children(|b| {
                        b.card().spacing(8).width(320).children(|b| {
                            b.heading("Save this position");
                            b.label("Name");
                            b.text_field("").placeholder("Driveway").on_submit(Msg::NameOk).bind(&mut ids.name_field);
                            b.row().spacing(8).justify(Justify::End).children(|b| {
                                b.button("Cancel").cancel_button().on_click(Msg::NameCancel);
                                b.button("Save").primary().default_button().on_click(Msg::NameOk);
                            });
                        });
                    });
                });
            });
        });
        let mut app = App {
            cx: cx.clone(),
            ids,
            cams,
            view: None,
            main: false,
            keeper,
            media,
            zero_copy: None,
            feeds: Vec::new(),
            search: None,
            found: Vec::new(),
            form_open: false,
            last_press: None,
            fallback: None,
            drawn: None,
            selected: None,
            dialogs: Dialogs::new(),
            pass: None,
            ptz: None,
            ptz_held: false,
            held: None,
            speed: 50,
            panel_shown: true,
            panel_at: None,
            panel_drag: None,
            confirm: None,
            ptz_busy: false,
            help: false,
            caps: Vec::new(),
            probing: Vec::new(),
            caps_in: Arc::new(Mutex::new(Vec::new())),
            caps_wake: None,
            zoom: 1.0,
            zoom_c: (0.5, 0.5),
            pan_drag: None,
            sound_on: false,
            desk_sound: (vibe_app::SOUND_AUTO, 100),
            kiosk: false,
            prefs_dirty: false,
            editing: None,
            naming: false,
            motion: Vec::new(),
            motion_in: Arc::new(Mutex::new(Vec::new())),
            motion_wake: None,
            watchers: Vec::new(),
            notes: Arc::new(Mutex::new(Vec::new())),
            notes_wake: None,
            ticks: 0,
        };
        if let Ok((tx, rx)) = Channel::create() {
            let _ = cx.watch(&rx, signals::READABLE, |_| Msg::MotionWake);
            app.motion_wake = Some((tx, rx));
        }
        if let Ok((tx, rx)) = Channel::create() {
            let _ = cx.watch(&rx, signals::READABLE, |_| Msg::Note);
            app.notes_wake = Some((tx, rx));
        }
        cx.watch_settings(|s| Msg::Settings(s.clone()));
        app.load_prefs();
        if let Ok((tx, rx)) = Channel::create() {
            let _ = cx.watch(&rx, signals::READABLE, |_| Msg::CapsWake);
            app.caps_wake = Some((tx, rx));
        }
        app.refresh_list(ui);
        app.sound_icon(ui);
        cx.every_visible(1000, Msg::Tick);
        if app.keeper.is_none() || app.media.is_none() {
            app.status(ui, "Start CCTV from the launcher: it needs the media and secrets capabilities");
        } else if app.cams.is_empty() {
            app.open_form(ui);
            app.find(ui);
        }
        app
    }

    fn status(&self, ui: &mut Ui<Msg>, s: &str) {
        ui.set_text(self.ids.status, s);
    }

    /// The view menu (all cameras, then each), the quality switch (one camera only) and Remove.
    fn refresh_list(&mut self, ui: &mut Ui<Msg>) {
        let mut items: Vec<&str> = alloc::vec!["All cameras"];
        items.extend(self.cams.iter().map(|c| c.name.as_str()));
        ui.set_items(self.ids.cams, &items);
        if self.view.is_some_and(|k| k >= self.cams.len()) {
            self.view = None;
        }
        ui.set_selected(self.ids.cams, Some(self.view.map_or(0, |k| k + 1)));
        if self.selected.is_some_and(|k| k >= self.cams.len()) {
            self.selected = None;
        }
        ui.set_enabled(self.ids.remove, self.target().is_some());
        ui.set_enabled(self.ids.quality, self.view.is_some());
        ui.set_enabled(self.ids.panel, self.view.is_some());
        if self.view.is_none() {
            ui.set_selected(self.ids.quality, Some(0));
        }
    }

    // ---- the streams -----------------------------------------------------------------------

    fn stop_feeds(&mut self, ui: &mut Ui<Msg>) {
        self.stop_ptz(ui);
        if !self.feeds.is_empty() {
            for f in &self.feeds {
                if let Some(w) = f.watch {
                    self.cx.cancel(w);
                }
            }
            // The compositor lets go of the buffers before the decoders' memory goes.
            self.cx.video_stop();
            self.feeds.clear();
        }
        self.drawn = None;
        self.redraw(ui);
    }

    /// The feeds of the current view: every camera's tile stream, or one camera's.
    fn start_feeds(&mut self, ui: &mut Ui<Msg>) {
        self.stop_feeds(ui);
        // Nothing plays under a form or a dialog: the video planes would cover them.
        if self.busy() || self.zero_copy != Some(true) || self.keeper.is_none() || self.media.is_none() {
            return;
        }
        if self.cams.is_empty() {
            self.status(ui, "No cameras: Add camera, or Find cameras");
            return;
        }
        let list: Vec<usize> = match self.view {
            Some(k) => alloc::vec![k],
            None => (0..self.cams.len()).collect(),
        };
        let main = self.view.is_some() && self.main;
        for (slot, k) in list.into_iter().enumerate() {
            self.start_feed(ui, k, slot as u8, main);
        }
        if let Some(k) = self.view {
            self.start_ptz(k);
        }
        self.probe_caps();
        self.apply_sound(ui);
        self.summary(ui);
        self.redraw(ui);
    }

    fn start_feed(&mut self, ui: &mut Ui<Msg>, k: usize, slot: u8, main: bool) {
        let (Some(keeper), Some(media)) = (&self.keeper, &self.media) else { return };
        let cam = self.cams[k].clone();
        let password = match keeper.read(&config::secret_name(cam.id)) {
            Ok(p) => p,
            Err(e) => {
                self.status(ui, &alloc::format!("{}: no password stored ({})", cam.name, vibe_rt::secret::error_text(e)));
                return;
            }
        };
        let Ok(media) = media.duplicate(vibe_rt::abi::rights::SAME) else { return };
        let Ok((wake_tx, wake_rx)) = Channel::create() else { return };
        let shared = Shared::new(wake_tx);
        let s2 = shared.clone();
        let name = cam.name.clone();
        let audio = self.view.is_some();
        let thread = thread::spawn(move || stream::run(s2, media, cam, main, audio, password)).ok();
        let watch = self.cx.watch(&wake_rx, signals::READABLE, |_| Msg::Wake).ok();
        self.feeds.push(Feed {
            cam: k,
            name,
            slot,
            base: slot * stream::POOL as u8,
            shared,
            thread,
            wake: wake_rx,
            watch,
            generation: 0,
            current: None,
            previous: VecDeque::new(),
            size: None,
            status: Status::Connecting,
            bufs: Vec::new(),
            skip: 1,
        });
    }

    /// The status line: the enlarged camera's state, or how many tiles play.
    fn summary(&mut self, ui: &mut Ui<Msg>) {
        let text = match (self.view, self.feeds.first()) {
            (Some(_), Some(f)) => {
                let t = status_text(&f.name, &f.status);
                let t = match (&self.fallback, &f.status) {
                    (Some(why), Status::Playing(..)) => alloc::format!("{t} ({why})"),
                    _ => t,
                };
                match self.ptz.as_ref().and_then(|r| r.error.as_ref()) {
                    Some(e) => alloc::format!("{t} \u{2014} pan/tilt: {e}"),
                    None => t,
                }
            }
            (Some(_), None) => String::new(),
            (None, _) => {
                let playing = self.feeds.iter().filter(|f| matches!(f.status, Status::Playing(..))).count();
                alloc::format!("{} of {} cameras live", playing, self.feeds.len())
            }
        };
        ui.set_text(self.ids.status, &text);
    }

    fn on_wake(&mut self, ui: &mut Ui<Msg>) {
        let mut changed = false;
        let mut too_large = None;
        for f in &mut self.feeds {
            let mut junk = Vec::new();
            while f.wake.read(&mut junk, &mut Vec::new()).is_ok() {}
            let (frame, generation, status, new_buffers) = {
                let mut s = f.shared.state.lock();
                s.woken = false;
                (s.frame.take(), s.generation, s.status.clone(), core::mem::take(&mut s.new_buffers))
            };
            // A new decoder: its buffers replace the old ones under the same numbers. No
            // `video_stop` here: registrations carry handles and go out on another queue, so a
            // stop sent with them could arrive after them and remove them.
            if let Status::Playing(w, h) = status {
                f.size = Some((w, h));
            }
            if !new_buffers.is_empty() {
                f.bufs.clear();
                for b in new_buffers {
                    if let Ok(dup) = b.vmo.duplicate(vibe_rt::abi::rights::SAME) {
                        f.bufs.push((b.index, dup, b.layout));
                    }
                    self.cx.video_buffer(f.base + b.index, b.vmo, skipped(b.layout, f.skip));
                }
            }
            if generation != f.generation {
                f.generation = generation;
                f.current = None;
                f.previous.clear();
            }
            if status != f.status {
                if let Status::Playing(w, h) = status {
                    f.size = Some((w, h));
                }
                if let Status::TooLarge(w, h) = status {
                    too_large = Some((w, h));
                }
                f.status = status;
                changed = true;
            }
            if let Some(fr) = frame
                && fr.generation == f.generation
            {
                if f.current.is_none() {
                    changed = true; // its tile's label shows from now on
                }
                if let Some(old) = f.current.replace(fr.buffer) {
                    f.previous.push_back((old, Instant::now()));
                }
            }
            let mut released = Vec::new();
            while let Some((_, at)) = f.previous.front() {
                if f.previous.len() <= HELD_MAX && at.elapsed() < Duration::from_millis(HOLD_MS) {
                    break;
                }
                if let Some((b, _)) = f.previous.pop_front() {
                    released.push(b);
                }
            }
            if !released.is_empty() {
                f.shared.state.lock().released.extend(released);
            }
        }
        if let Some((w, h)) = too_large
            && self.main
            && self.view.is_some()
        {
            // The full stream is beyond the Pi 3's decoder: play the tile stream instead.
            vibe_rt::println!("cctv: full quality is {w}x{h}, above the Pi 3's 1920x1080: set the camera to 1080p in the Tapo app");
            self.fallback = Some(String::from("full needs 1080p"));
            self.main = false;
            ui.set_selected(self.ids.quality, Some(0));
            self.start_feeds(ui);
            return;
        }
        if changed {
            self.summary(ui);
        }
        self.redraw(ui);
        self.reskip(ui);
        self.show(ui);
    }

    /// Rows the display should read of feed `f`'s pictures shown in `pic`: the HVS scales by
    /// reading every source row, and two pictures side by side, each shrunk to a small tile,
    /// were more rows per screen line than it reads in a line's time (it underflowed: "hvs:
    /// underflow with 2 video planes"). Reading every second or fourth row (a buffer
    /// registered with its row pitches multiplied, its height divided) keeps at most about
    /// 1.5 source rows per screen row.
    fn skip_for(h: u32, pic: Rect) -> u32 {
        let mut skip = 1;
        while skip < 4 && (h / skip) as i32 * 2 > pic.h * 3 {
            skip *= 2;
        }
        skip
    }

    /// Registers a feed's buffers again when the rows it should read changed (the tiles were
    /// resized).
    fn reskip(&mut self, ui: &mut Ui<Msg>) {
        let places = self.places(ui);
        for ((cell, _), f) in places.iter().zip(self.feeds.iter_mut()) {
            let Some((w, h)) = f.size else { continue };
            let z = if self.view.is_some() { self.zoom } else { 1.0 };
            let skip = Self::skip_for((h as f32 / z) as u32, fit(w, h, *cell));
            if skip == f.skip {
                continue;
            }
            f.skip = skip;
            for (i, dup, layout) in &f.bufs {
                if let Ok(h) = dup.duplicate(vibe_rt::abi::rights::SAME) {
                    self.cx.video_buffer(f.base + i, h, skipped(*layout, skip));
                }
            }
        }
    }

    /// Each feed's place in the canvas (canvas coordinates): its cell, and the picture in it.
    fn places(&self, ui: &mut Ui<Msg>) -> Vec<(Rect, Option<Rect>)> {
        let c = ui.rect(self.ids.canvas);
        let gap = if self.feeds.len() > 1 { ui.px(GAP) } else { 0 };
        cells(self.feeds.len(), c.w, c.h, gap)
            .into_iter()
            .zip(&self.feeds)
            .map(|(cell, f)| (cell, f.size.filter(|_| f.current.is_some()).map(|(w, h)| fit(w, h, cell))))
            .collect()
    }

    /// The canvas: black, transparent where pictures show, each tile's name over its picture
    /// (grid) or its state where there is none yet. Drawn only when that changes.
    fn redraw(&mut self, ui: &mut Ui<Msg>) {
        let places = self.places(ui);
        let grid = self.view.is_none();
        let selected = if grid { self.selected } else { None };
        let panel = self.panel_layout(ui);
        let names: Vec<String> = self.ptz.as_ref().map(|r| r.presets.iter().map(|p| p.name.clone()).collect()).unwrap_or_default();
        let canvas = ui.rect(self.ids.canvas);
        let tiles: Vec<Tile> = places
            .iter()
            .zip(&self.feeds)
            .map(|((cell, pic), f)| {
                let cam = self.cams.get(f.cam);
                let caps = cam.and_then(|c| self.caps.iter().find(|(id, _)| *id == c.id)).map(|x| x.1).unwrap_or_default();
                let moving = cam.is_some_and(|c| self.motion.iter().any(|(id, _)| *id == c.id));
                let mut labels: Vec<String> = Vec::new();
                if moving {
                    labels.push(String::from("MOTION"));
                }
                if caps.onvif {
                    labels.push(String::from("ONVIF"));
                }
                if caps.ptz {
                    labels.push(String::from("PTZ"));
                }
                if !grid && self.zoom > 1.0 {
                    labels.push(alloc::format!("{:.1}\u{d7}", self.zoom));
                }
                (*cell, *pic, f.name.clone(), status_text(&f.name, &f.status), selected == Some(f.cam), (labels, moving))
            })
            .collect();
        // What is drawn, as one value: drawn again only when it changes.
        let mut want: Vec<(Rect, String, bool)> = tiles
            .iter()
            .map(|(cell, pic, name, state, sel, (labels, _))| match pic {
                Some(p) => (*p, alloc::format!("{name}|{labels:?}"), *sel),
                None => (*cell, state.clone(), *sel),
            })
            .collect();
        if let Some(l) = &panel {
            want.push((l.frame, alloc::format!("{}|{:?}|{:?}|{:?}|{}", self.speed, names, self.held, self.confirm, self.ptz_busy), true));
        }
        if self.help {
            want.push((Rect::EMPTY, String::from("help"), grid));
        }
        if self.drawn.as_ref() == Some(&want) {
            return;
        }
        let (speed, held, confirm, busy, help) = (self.speed, self.held, self.confirm, self.ptz_busy, self.help);
        let area = Rect::new(0, 0, canvas.w, canvas.h);
        ui.draw_canvas(self.ids.canvas, |d| {
            d.canvas.clear(Color::BLACK);
            let pad = d.px(8);
            let accent = d.theme.colors.accent;
            for (cell, pic, name, state, sel, (labels, moving)) in &tiles {
                match pic {
                    Some(p) => {
                        d.canvas.fill_rect_copy(*p, Color::TRANSPARENT);
                        if grid {
                            // The name on a translucent strip: drawn over the picture by the
                            // display (the window's alpha is kept over video).
                            let h = d.px(26);
                            let w = (TextRole::Small.measure(d.theme, name) as i32 + 2 * pad).min(p.w);
                            let strip = Rect::new(p.x, p.bottom() - h, w, h);
                            d.canvas.fill_rect_copy(strip, Color(0xA000_0000));
                            d.text(TextRole::Small, Point::new(strip.x + pad, strip.bottom() - d.px(8)), name, Color::WHITE);
                        }
                        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                        panel::badges(d, *p, &labels);
                    }
                    None => {
                        d.canvas.fill_rect(*cell, Color(0xFF1A_1A1A));
                        let tw = TextRole::Small.measure(d.theme, state) as i32;
                        let x = cell.x + ((cell.w - tw) / 2).max(pad);
                        d.text(TextRole::Small, Point::new(x, cell.y + cell.h / 2), state, Color(0xFFB0_B0B0));
                    }
                }
                if *sel || *moving {
                    // The selected tile's frame (red while it sees motion), over the picture's
                    // edge (opaque: shown over the video like the name strip).
                    let r = pic.unwrap_or(*cell);
                    let t = d.px(3);
                    let accent = if *moving { Color(0xFFE0_3030) } else { accent };
                    for e in [
                        Rect::new(r.x, r.y, r.w, t),
                        Rect::new(r.x, r.bottom() - t, r.w, t),
                        Rect::new(r.x, r.y, t, r.h),
                        Rect::new(r.right() - t, r.y, t, r.h),
                    ] {
                        d.canvas.fill_rect_copy(e, accent);
                    }
                }
            }
            if let Some(l) = &panel {
                panel::draw(d, l, &panel::View { presets: &names, speed, held, confirm, busy });
            }
            if help {
                panel::help(d, area, if grid { HELP_GRID } else { HELP_ONE });
            }
        });
        self.drawn = Some(want);
    }

    /// The pan/tilt panel's place (canvas coordinates) when it is shown: the enlarged camera
    /// with pan/tilt ready. By default at the picture's bottom right; kept inside the canvas.
    fn panel_layout(&self, ui: &mut Ui<Msg>) -> Option<panel::Layout> {
        if self.view.is_none() || !self.panel_shown || !self.ptz.as_ref().is_some_and(|r| r.ready) {
            return None;
        }
        let n = self.ptz.as_ref().map_or(0, |r| r.presets.len());
        let scale = ui.theme().scale;
        let px = |v: i32| scale.px(v);
        let (w, h) = panel::size(n, &px);
        let c = ui.rect(self.ids.canvas);
        let pic = self.places(ui).first().and_then(|(_, p)| *p).unwrap_or(Rect::new(0, 0, c.w, c.h));
        let m = px(12);
        let at = self.panel_at.unwrap_or(Point::new(pic.right() - w - m, pic.bottom() - h - m));
        let at = Point::new(at.x.clamp(0, (c.w - w).max(0)), at.y.clamp(0, (c.h - h).max(0)));
        Some(panel::layout(at, n, &px))
    }

    /// Each feed's current picture on its plane.
    fn show(&mut self, ui: &mut Ui<Msg>) {
        let c = ui.rect(self.ids.canvas);
        let places = self.places(ui);
        for ((_, pic), f) in places.iter().zip(&self.feeds) {
            if let (Some(p), Some(index), Some((w, h))) = (pic, f.current, f.size) {
                // The shown part of the picture (digital zoom of the enlarged camera), in the
                // registered buffer's rows (every `skip`th).
                let z = if self.view.is_some() { self.zoom } else { 1.0 };
                let (cw, ch) = (w as f32 / z, h as f32 / z);
                let x0 = (self.zoom_c.0 * w as f32 - cw / 2.0).clamp(0.0, w as f32 - cw);
                let y0 = (self.zoom_c.1 * h as f32 - ch / 2.0).clamp(0.0, h as f32 - ch);
                let (x0, y0) = if z > 1.0 { (x0, y0) } else { (0.0, 0.0) };
                let sk = f.skip as f32;
                let even = |v: f32| (v as i32) & !1;
                let crop = Rect::new(even(x0), even(y0 / sk), even(cw).max(2), even(ch / sk).max(2));
                self.cx.video_show_in(f.slot, f.base + index as u8, p.translate(c.x, c.y), crop);
            }
        }
    }

    /// The camera whose tile is at `pos` (canvas coordinates), in the grid.
    fn tile_at(&self, ui: &mut Ui<Msg>, pos: Point) -> Option<usize> {
        if self.view.is_some() {
            return None;
        }
        let places = self.places(ui);
        places.iter().zip(&self.feeds).find(|((cell, _), _)| cell.contains(pos)).map(|(_, f)| f.cam)
    }

    fn set_view(&mut self, ui: &mut Ui<Msg>, view: Option<usize>) {
        if view == self.view {
            return;
        }
        // Back in the grid, the camera that was enlarged stays selected.
        if let Some(k) = self.view.or(view) {
            self.selected = Some(k);
        }
        self.view = view;
        self.fallback = None;
        self.zoom = 1.0;
        self.zoom_c = (0.5, 0.5);
        self.prefs_dirty = true;
        if view.is_none() {
            self.main = false;
        }
        ui.set_selected(self.ids.quality, Some(self.main as usize));
        self.refresh_list(ui);
        self.start_feeds(ui);
    }

    /// A form, the passphrase card or a dialog is up.
    fn busy(&self) -> bool {
        self.form_open || self.pass.is_some() || self.dialogs.is_open()
    }

    /// The camera Remove acts on: the enlarged one, else the grid's selection.
    fn target(&self) -> Option<usize> {
        self.view.or(self.selected).filter(|&k| k < self.cams.len())
    }

    fn select(&mut self, ui: &mut Ui<Msg>, k: Option<usize>) {
        if k != self.selected {
            self.selected = k;
            ui.set_enabled(self.ids.remove, self.target().is_some());
            self.redraw(ui);
        }
    }

    /// Moves the grid's selection by `d` (arrow keys).
    fn move_selection(&mut self, ui: &mut Ui<Msg>, d: i32) {
        let n = self.cams.len() as i32;
        if n == 0 || self.view.is_some() {
            return;
        }
        let k = match self.selected {
            Some(k) => (k as i32 + d).rem_euclid(n),
            None => 0,
        };
        self.select(ui, Some(k as usize));
    }

    // ---- pan/tilt ---------------------------------------------------------------------------

    fn start_ptz(&mut self, k: usize) {
        let Some(keeper) = &self.keeper else { return };
        let cam = self.cams[k].clone();
        let Ok(password) = keeper.read(&config::secret_name(cam.id)) else { return };
        let Ok((tx, rx)) = Channel::create() else { return };
        let p = Ptz::new(tx);
        let p2 = p.clone();
        let thread = thread::spawn(move || ptz::run(p2, cam, password)).ok();
        let watch = self.cx.watch(&rx, signals::READABLE, |_| Msg::PtzWake).ok();
        self.ptz = Some(PtzRun { p, wake: rx, watch, thread, ready: false, presets: Vec::new(), error: None });
    }

    fn stop_ptz(&mut self, ui: &mut Ui<Msg>) {
        if let Some(r) = self.ptz.take() {
            if let Some(w) = r.watch {
                self.cx.cancel(w);
            }
            drop(r);
        }
        self.ptz_held = false;
        self.held = None;
        self.confirm = None;
        self.ptz_busy = false;
        ui.set_visible(self.ids.presets, false);
    }

    fn on_ptz(&mut self, ui: &mut Ui<Msg>) {
        let Some(r) = &mut self.ptz else { return };
        let mut junk = Vec::new();
        while r.wake.read(&mut junk, &mut Vec::new()).is_ok() {}
        let mut s = r.p.state.lock();
        if !core::mem::take(&mut s.changed) {
            return;
        }
        let (ready, presets, error) = (s.ready, s.presets.clone(), s.error.clone());
        drop(s);
        if presets != r.presets {
            let mut items: Vec<&str> = alloc::vec!["Presets"];
            items.extend(presets.iter().map(|p| p.name.as_str()));
            ui.set_items(self.ids.presets, &items);
            ui.set_selected(self.ids.presets, Some(0));
            ui.set_visible(self.ids.presets, !presets.is_empty());
            r.presets = presets;
            self.drawn = None;
        }
        r.error = error;
        self.ptz_busy = false;
        if ready != r.ready {
            r.ready = ready;
            self.drawn = None;
        }
        self.redraw(ui);
        self.summary(ui);
    }

    fn ptz_send(&self, c: Cmd) {
        if let Some(r) = self.ptz.as_ref().filter(|r| r.ready) {
            r.p.send(c);
        }
    }

    /// Finds once per run what each camera offers (ONVIF, PTZ), on a thread each.
    fn probe_caps(&mut self) {
        let Some(keeper) = &self.keeper else { return };
        let Some((tx, _)) = &self.caps_wake else { return };
        for c in &self.cams {
            if self.probing.contains(&c.id) || self.caps.iter().any(|(id, _)| *id == c.id) {
                continue;
            }
            let Ok(pw) = keeper.read(&config::secret_name(c.id)) else { continue };
            let Ok(tx) = vibe_rt::handle::AsHandle::as_handle(tx).duplicate(vibe_rt::abi::rights::SAME).map(Channel::from_handle) else {
                continue;
            };
            let (cam, out) = (c.clone(), self.caps_in.clone());
            if thread::spawn(move || {
                let caps = ptz::probe(&cam, pw.as_slice());
                out.lock().push((cam.id, caps));
                let _ = tx.write(&[1], &mut Vec::new());
            })
            .is_ok()
            {
                self.probing.push(c.id);
            }
        }
    }

    fn on_caps(&mut self, ui: &mut Ui<Msg>) {
        if let Some((_, rx)) = &self.caps_wake {
            let mut junk = Vec::new();
            while rx.read(&mut junk, &mut Vec::new()).is_ok() {}
        }
        let got: Vec<(u32, Option<Caps>)> = core::mem::take(&mut *self.caps_in.lock());
        for (id, c) in got {
            self.probing.retain(|x| *x != id);
            // Unreachable for now: asked again at the next start of the feeds (or the tick).
            if let Some(c) = c {
                self.caps.retain(|(x, _)| *x != id);
                self.caps.push((id, c));
            }
        }
        self.redraw(ui);
    }

    /// Turns the camera at `speed` in direction `(x, y)` until released.
    fn ptz_move(&mut self, ui: &mut Ui<Msg>, x: f32, y: f32) {
        let k = self.speed as f32 / 100.0;
        self.ptz_send(Cmd::Move(x * k, y * k));
        self.ptz_held = true;
        self.held = Some((x, y));
        self.redraw(ui);
    }

    fn ptz_release(&mut self, ui: &mut Ui<Msg>) {
        if self.ptz_held {
            self.ptz_held = false;
            self.held = None;
            self.ptz_send(Cmd::Stop);
            self.redraw(ui);
        }
    }

    fn ptz_speed(&mut self, ui: &mut Ui<Msg>, d: i32) {
        self.speed = (self.speed as i32 + d).clamp(10, 100) as u32;
        self.prefs_dirty = true;
        self.redraw(ui);
    }

    fn ptz_goto(&mut self, ui: &mut Ui<Msg>, k: usize) {
        let t = self.ptz.as_ref().and_then(|r| r.presets.get(k)).map(|p| p.token.clone());
        match t {
            Some(t) => self.ptz_send(Cmd::Goto(t)),
            None => self.status(ui, &alloc::format!("No preset {}", k + 1)),
        }
    }

    /// Shows or hides the pan/tilt panel (toolbar, P, its own ×).
    fn toggle_panel(&mut self, ui: &mut Ui<Msg>) {
        self.panel_shown = !self.panel_shown;
        self.prefs_dirty = true;
        if self.panel_shown && !self.ptz.as_ref().is_some_and(|r| r.ready) {
            self.status(ui, "Pan/tilt is not ready for this camera");
        }
        self.redraw(ui);
    }

    /// The next (`d` = 1) or previous camera, enlarged.
    fn step_camera(&mut self, ui: &mut Ui<Msg>, d: i32) {
        let n = self.cams.len() as i32;
        if let (Some(k), true) = (self.view, n > 0) {
            self.set_view(ui, Some((k as i32 + d).rem_euclid(n) as usize));
        }
    }

    /// The keyboard (see `HELP_GRID`, `HELP_ONE`).
    fn key(&mut self, ui: &mut Ui<Msg>, key: Key, mods: Modifiers) {
        let one = self.view.is_some();
        if self.help && key != Key::Char('?') && key != Key::Char('/') {
            self.help = false;
            self.redraw(ui);
        }
        match key {
            Key::Char('?') | Key::Char('/') => {
                self.help = !self.help;
                self.redraw(ui);
            }
            Key::Char('f') | Key::Char('F') => {
                let on = !self.cx.fullscreen();
                self.cx.set_fullscreen(on);
            }
            Key::Escape => {
                if self.confirm.take().is_some() {
                    self.redraw(ui);
                } else if self.cx.fullscreen() {
                    self.cx.set_fullscreen(false);
                } else {
                    self.set_view(ui, None);
                }
            }
            Key::Left | Key::Right | Key::Up | Key::Down if one => {
                // One camera: the arrow keys turn it while held (key repeats change nothing).
                if !self.ptz_held {
                    let (x, y) = match key {
                        Key::Left => (-1.0, 0.0),
                        Key::Right => (1.0, 0.0),
                        Key::Up => (0.0, 1.0),
                        _ => (0.0, -1.0),
                    };
                    self.ptz_move(ui, x, y);
                }
            }
            Key::Left | Key::Up => self.move_selection(ui, -1),
            Key::Right | Key::Down => self.move_selection(ui, 1),
            Key::Enter if !one => {
                if let Some(k) = self.selected {
                    self.set_view(ui, Some(k));
                }
            }
            Key::Delete => self.ask_remove(ui),
            Key::Char(c @ '1'..='9') if !mods.ctrl => {
                let k = c as usize - '1' as usize;
                if one {
                    self.ptz_goto(ui, k);
                } else if k < self.cams.len() {
                    self.set_view(ui, Some(k));
                }
            }
            Key::Char(' ') if one => {
                self.ptz_send(Cmd::Stop);
            }
            Key::Char('c') | Key::Char('C') => self.snapshot(ui),
            Key::Char('m') | Key::Char('M') => self.toggle_sound(ui),
            Key::Char('e') | Key::Char('E') => self.edit_form(ui),
            Key::Char('0') if one => self.zoom_by(ui, 0.0, (0.5, 0.5)),
            Key::Char('z') | Key::Char('Z') if one => self.zoom_by(ui, 1.25, self.zoom_c),
            Key::Char('x') | Key::Char('X') if one => self.zoom_by(ui, 0.8, self.zoom_c),
            Key::Char('+') | Key::Char('=') if one => self.ptz_speed(ui, 10),
            Key::Char('-') | Key::Char('_') if one => self.ptz_speed(ui, -10),
            Key::Char('p') | Key::Char('P') if one => self.toggle_panel(ui),
            Key::Char('g') | Key::Char('G') => self.set_view(ui, None),
            Key::Char('n') | Key::Char('N') if one => self.step_camera(ui, 1),
            Key::Char('b') | Key::Char('B') if one => self.step_camera(ui, -1),
            _ => {}
        }
    }

    // ---- remembered settings ---------------------------------------------------------------

    fn load_prefs(&mut self) {
        let p = vibe_rt::fs::read(prefs::PATH).map(|b| prefs::parse(core::str::from_utf8(&b).unwrap_or(""))).unwrap_or_default();
        self.speed = p.speed;
        self.panel_shown = p.panel;
        self.panel_at = p.panel_at.map(|(x, y)| Point::new(x, y));
        self.sound_on = p.sound;
        self.kiosk = p.kiosk;
        self.view = p.view.and_then(|id| self.cams.iter().position(|c| c.id == id));
        if self.kiosk {
            // Kiosk: every camera, the whole screen.
            self.view = None;
            self.cx.set_fullscreen(true);
        }
    }

    fn save_prefs(&mut self) {
        if !core::mem::take(&mut self.prefs_dirty) {
            return;
        }
        let p = Prefs {
            view: self.view.and_then(|k| self.cams.get(k)).map(|c| c.id),
            speed: self.speed,
            panel: self.panel_shown,
            panel_at: self.panel_at.map(|p| (p.x, p.y)),
            sound: self.sound_on,
            kiosk: self.kiosk,
        };
        let _ = vibe_rt::fs::create_dir_all("/data/etc");
        if let Err(e) = vibe_rt::fs::write(prefs::PATH, prefs::write(&p).as_bytes()) {
            vibe_rt::println!("cctv: {} could not be written ({e:?})", prefs::PATH);
        }
    }

    fn toggle_kiosk(&mut self, ui: &mut Ui<Msg>) {
        self.kiosk = !self.kiosk;
        self.prefs_dirty = true;
        let old = vibe_rt::fs::read(prefs::AUTOSTART).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
        let _ = vibe_rt::fs::create_dir_all("/data/etc");
        let r = vibe_rt::fs::write(prefs::AUTOSTART, prefs::autostart(&old, self.kiosk).as_bytes());
        let msg = match (r, self.kiosk) {
            (Err(e), _) => alloc::format!("{} could not be written ({e:?})", prefs::AUTOSTART),
            (Ok(_), true) => String::from("Kiosk mode on: CCTV starts with the desktop, fullscreen on all cameras (the house button turns it off)"),
            (Ok(_), false) => String::from("Kiosk mode off: CCTV no longer starts with the desktop"),
        };
        // The change shows at once: on, every camera on the whole screen; off, a window again.
        if self.kiosk {
            self.set_view(ui, None);
            self.cx.set_fullscreen(true);
        } else {
            self.cx.set_fullscreen(false);
        }
        self.status(ui, &msg);
    }

    // ---- motion ---------------------------------------------------------------------------

    /// One motion watcher per camera (stopped and started again when the list changes).
    fn start_watchers(&mut self) {
        for w in self.watchers.drain(..) {
            w.quit.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        let (Some(keeper), Some((tx, _))) = (&self.keeper, &self.motion_wake) else { return };
        for c in &self.cams {
            let Ok(pw) = keeper.read(&config::secret_name(c.id)) else { continue };
            let Ok(tx) = vibe_rt::handle::AsHandle::as_handle(tx).duplicate(vibe_rt::abi::rights::SAME).map(Channel::from_handle) else {
                continue;
            };
            let m = Motion::new(self.motion_in.clone(), tx);
            let (m2, cam) = (m.clone(), c.clone());
            if thread::spawn(move || ptz::watch_motion(m2, cam, pw)).is_ok() {
                self.watchers.push(m);
            }
        }
    }

    fn on_motion(&mut self, ui: &mut Ui<Msg>) {
        if let Some((_, rx)) = &self.motion_wake {
            let mut junk = Vec::new();
            while rx.read(&mut junk, &mut Vec::new()).is_ok() {}
        }
        let got: Vec<(u32, bool)> = core::mem::take(&mut *self.motion_in.lock());
        for (id, on) in got {
            let was = self.motion.iter().position(|(x, _)| *x == id);
            match (on, was) {
                // Still moving: the time it began stays (the tile clears 30 s after it).
                (true, Some(_)) => {}
                (true, None) => {
                    self.motion.push((id, Instant::now()));
                    if let Some(c) = self.cams.iter().find(|c| c.id == id) {
                        vibe_rt::println!("cctv: {}: motion", c.name);
                    }
                }
                (false, Some(k)) => {
                    self.motion.remove(k);
                }
                (false, None) => {}
            }
        }
        self.redraw(ui);
    }

    /// Motion is shown for at most this long after it began, unless the camera says it ended
    /// sooner (some never do).
    fn motion_expire(&mut self, ui: &mut Ui<Msg>) {
        let n = self.motion.len();
        self.motion.retain(|(_, at)| at.elapsed() < Duration::from_secs(30));
        if self.motion.len() != n {
            self.redraw(ui);
        }
    }

    fn on_note(&mut self, ui: &mut Ui<Msg>) {
        if let Some((_, rx)) = &self.notes_wake {
            let mut junk = Vec::new();
            while rx.read(&mut junk, &mut Vec::new()).is_ok() {}
        }
        let notes: Vec<String> = core::mem::take(&mut *self.notes.lock());
        if let Some(n) = notes.last() {
            self.status(ui, n);
        }
    }

    // ---- snapshots ------------------------------------------------------------------------

    /// The enlarged (or selected) camera's current picture, encoded to JPEG by the VideoCore
    /// on a thread, into /data/snapshots.
    fn snapshot(&mut self, ui: &mut Ui<Msg>) {
        let want = self.view.or(self.selected);
        let Some(f) = self.feeds.iter().find(|f| Some(f.cam) == want).or(if self.feeds.len() == 1 { self.feeds.first() } else { None })
        else {
            self.status(ui, "Select a camera for a snapshot");
            return;
        };
        let (Some(index), Some((w, h))) = (f.current, f.size) else {
            self.status(ui, "No picture yet");
            return;
        };
        let Some((_, dup, _)) = f.bufs.iter().find(|(i, _, _)| *i as usize == index) else { return };
        let size = crate::decoder::output_size(w, h);
        // Copied now: the buffer goes back to the decoder soon.
        let pixels = match dup.duplicate(vibe_rt::abi::rights::SAME).map(vibe_rt::vmo::Vmo::from_handle).and_then(|v| v.map(0, size, vibe_rt::abi::vm::READ)) {
            // SAFETY: the decoder does not write a buffer the window holds (it is current).
            Ok(m) => unsafe { m.as_slice() }.to_vec(),
            Err(e) => {
                self.status(ui, &alloc::format!("The picture could not be read ({e:?})"));
                return;
            }
        };
        let (Some(media), Some((tx, _))) = (&self.media, &self.notes_wake) else { return };
        let (Ok(media), Ok(tx)) = (
            media.duplicate(vibe_rt::abi::rights::SAME),
            vibe_rt::handle::AsHandle::as_handle(tx).duplicate(vibe_rt::abi::rights::SAME).map(Channel::from_handle),
        ) else {
            return;
        };
        let t = vibe_rt::time::DateTime::now_utc().ok();
        let stamp = t.map_or(String::from("now"), |t| alloc::format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second));
        let safe: String = f.name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let path = alloc::format!("/data/snapshots/{safe}-{stamp}.jpg");
        let notes = self.notes.clone();
        self.status(ui, "Taking a snapshot\u{2026}");
        let _ = thread::spawn(move || {
            // JPEG from the VideoCore; when its encoder does not answer (it can time out while
            // decoders are busy), an uncompressed BMP converted here.
            let (data, path) = match encode_jpeg(&media, &pixels, w, h) {
                Ok(jpeg) => (Ok(jpeg), path),
                Err(e) => {
                    vibe_rt::println!("cctv: JPEG encoder: {e}: saving a BMP instead");
                    (to_bmp(&pixels, w, h).ok_or_else(|| String::from("the picture could not be converted")), path.replace(".jpg", ".bmp"))
                }
            };
            let msg = match data {
                Ok(bytes) => {
                    let _ = vibe_rt::fs::create_dir_all("/data/snapshots");
                    match vibe_rt::fs::write(&path, &bytes) {
                        Ok(_) => alloc::format!("Snapshot saved: {path} ({} KB)", bytes.len() / 1024),
                        Err(e) => alloc::format!("{path} could not be written ({e:?})"),
                    }
                }
                Err(e) => alloc::format!("Snapshot failed: {e}"),
            };
            vibe_rt::println!("cctv: {msg}");
            notes.lock().push(msg);
            let _ = tx.write(&[1], &mut Vec::new());
        });
    }

    // ---- sound ----------------------------------------------------------------------------

    fn desk_dest(&self) -> (vibe_rt::audio::Dest, i32) {
        (vibe_rt::audio::Dest::from_setting(self.desk_sound.0), vibe_rt::audio::volume_centi_db(self.desk_sound.1))
    }

    /// Tells the enlarged camera's stream whether to play its sound.
    fn apply_sound(&mut self, ui: &mut Ui<Msg>) {
        let want = (self.sound_on && self.view.is_some()).then(|| self.desk_dest());
        for f in &self.feeds {
            f.shared.state.lock().sound = want;
        }
        let _ = ui;
    }

    /// The toolbar's speaker: on or muted.
    fn sound_icon(&self, ui: &mut Ui<Msg>) {
        let on = self.sound_on;
        ui.rebuild(self.ids.sound, |b| {
            b.icon_button(if on { Icon::Volume } else { Icon::VolumeMute })
                .tooltip(if on { "Sound of the enlarged camera: on (M)" } else { "Sound of the enlarged camera: off (M)" })
                .on_click(Msg::Sound);
        });
    }

    fn toggle_sound(&mut self, ui: &mut Ui<Msg>) {
        self.sound_on = !self.sound_on;
        self.prefs_dirty = true;
        self.sound_icon(ui);
        self.apply_sound(ui);
        let has = self.feeds.first().is_some_and(|f| f.shared.state.lock().has_sound);
        let msg = match (self.sound_on, self.view.is_some(), has) {
            (false, _, _) => "Sound off",
            (true, false, _) => "Sound on: enlarge a camera to hear it",
            (true, true, false) => "Sound on, but this stream has no G.711 sound",
            (true, true, true) => "Sound on",
        };
        self.status(ui, msg);
    }

    // ---- naming presets, editing cameras ----------------------------------------------------

    fn open_name(&mut self, ui: &mut Ui<Msg>) {
        let Some(r) = self.ptz.as_ref().filter(|r| r.ready) else { return };
        if r.presets.len() >= panel::PRESETS_MAX {
            self.status(ui, "Presets are full: remove one first (right-click it)");
            return;
        }
        let n = (1..).find(|n| !r.presets.iter().any(|p| p.name == alloc::format!("Position {n}"))).unwrap_or(1);
        ui.set_text(self.ids.name_field, &alloc::format!("Position {n}"));
        ui.select_text(self.ids.name_field, 0..ui.text(self.ids.name_field).len());
        ui.set_visible(self.ids.name_card, true);
        ui.focus(self.ids.name_field);
        self.naming = true;
    }

    fn close_name(&mut self, ui: &mut Ui<Msg>, save: bool) {
        if save {
            let name: String = ui.text(self.ids.name_field).trim().chars().filter(|c| !c.is_control()).take(32).collect();
            if !name.is_empty() {
                self.ptz_send(Cmd::Save(name));
                self.ptz_busy = true;
            }
        }
        ui.set_visible(self.ids.name_card, false);
        self.naming = false;
        ui.focus(self.ids.canvas);
        self.redraw(ui);
    }

    fn edit_form(&mut self, ui: &mut Ui<Msg>) {
        let Some(k) = self.target() else {
            self.status(ui, "Select a camera to edit");
            return;
        };
        let c = self.cams[k].clone();
        self.open_form(ui);
        self.editing = Some(k);
        ui.set_text(self.ids.form_title, &alloc::format!("Edit {}", c.name));
        ui.set_text(self.ids.name, &c.name);
        ui.set_text(self.ids.host, &c.host);
        ui.set_text(self.ids.user, &c.user);
        ui.set_text(self.ids.found, "Leave the password empty to keep the stored one.");
    }

    // ---- zoom -----------------------------------------------------------------------------

    /// Zooms the enlarged camera by `f` about the picture point `at` (fractions).
    fn zoom_by(&mut self, ui: &mut Ui<Msg>, f: f32, at: (f32, f32)) {
        if self.view.is_none() {
            return;
        }
        let z = if f == 0.0 { 1.0 } else { (self.zoom * f).clamp(1.0, 4.0) };
        // The point under the pointer stays there.
        let k = self.zoom / z;
        self.zoom_c = (at.0 + (self.zoom_c.0 - at.0) * k, at.1 + (self.zoom_c.1 - at.1) * k);
        self.zoom = z;
        self.clamp_zoom();
        self.drawn = None;
        self.reskip(ui);
        self.redraw(ui);
        self.show(ui);
    }

    fn clamp_zoom(&mut self) {
        let half = 0.5 / self.zoom;
        self.zoom_c = (self.zoom_c.0.clamp(half, 1.0 - half), self.zoom_c.1.clamp(half, 1.0 - half));
    }

    /// The picture point (fractions of the whole picture) under `pos` (canvas coordinates).
    fn pic_point(&self, ui: &mut Ui<Msg>, pos: Point) -> Option<(f32, f32)> {
        let p = self.places(ui).first().and_then(|(_, p)| *p)?;
        if !p.contains(pos) {
            return None;
        }
        let fx = (pos.x - p.x) as f32 / p.w.max(1) as f32;
        let fy = (pos.y - p.y) as f32 / p.h.max(1) as f32;
        let half = 0.5 / self.zoom;
        Some((self.zoom_c.0 - half + fx / self.zoom, self.zoom_c.1 - half + fy / self.zoom))
    }

    // ---- removing, backing up, restoring ----------------------------------------------------

    fn ask_remove(&mut self, ui: &mut Ui<Msg>) {
        let Some(k) = self.target() else { return };
        self.stop_feeds(ui);
        let name = self.cams[k].name.clone();
        self.dialogs.message(
            ui,
            MessageBox::new(&alloc::format!("Remove {name}?"), "Its address, user and stored password are deleted. A backup keeps them.")
                .icon(Icon::Warning)
                .destructive("Remove")
                .cancel("Cancel"),
            Msg::RemoveAnswer,
        );
    }

    fn ask_backup(&mut self, ui: &mut Ui<Msg>) {
        if self.cams.is_empty() {
            self.status(ui, "No cameras to back up");
            return;
        }
        self.stop_feeds(ui);
        self.dialogs.file(
            ui,
            FileDialog::save(&cctv::backup::file_name()).title("Back up cameras").dir("/data").filter("CCTV backups", &["vcb"]),
            Msg::BackupPath,
        );
    }

    fn ask_restore(&mut self, ui: &mut Ui<Msg>) {
        self.stop_feeds(ui);
        self.dialogs.file(
            ui,
            FileDialog::open().title("Restore cameras").dir("/data").filter("CCTV backups", &["vcb"]),
            Msg::RestorePath,
        );
    }

    /// The passphrase card: two fields to seal a backup, one to open it.
    fn open_pass(&mut self, ui: &mut Ui<Msg>, pass: Pass) {
        let (title, text, twice) = match &pass {
            Pass::Backup(path) => (
                "Back up cameras",
                alloc::format!(
                    "{} camera(s) and their passwords go into {path}, encrypted with this passphrase (at least 8 characters). Without it the file cannot be read: keep it safe.",
                    self.cams.len()
                ),
                true,
            ),
            Pass::Restore(path, _) => (
                "Restore cameras",
                alloc::format!("The cameras in {path} replace the ones here. The passphrase the backup was made with:"),
                false,
            ),
        };
        ui.set_text(self.ids.pass_title, title);
        ui.set_text(self.ids.pass_text, &text);
        ui.set_text(self.ids.pass_error, "");
        ui.wipe_text(self.ids.pass1);
        ui.wipe_text(self.ids.pass2);
        ui.set_visible(self.ids.pass2, twice);
        ui.set_visible(self.ids.pass2_label, twice);
        ui.set_visible(self.ids.pass_card, true);
        ui.focus(self.ids.pass1);
        self.pass = Some(pass);
    }

    fn close_pass(&mut self, ui: &mut Ui<Msg>) {
        ui.wipe_text(self.ids.pass1);
        ui.wipe_text(self.ids.pass2);
        ui.set_visible(self.ids.pass_card, false);
        self.pass = None;
        ui.focus(self.ids.canvas);
        self.start_feeds(ui);
    }

    fn pass_ok(&mut self, ui: &mut Ui<Msg>) {
        let Some(pass) = self.pass.take() else { return };
        let r = match &pass {
            Pass::Backup(path) => self.do_backup(ui, path),
            Pass::Restore(_, bytes) => self.do_restore(ui, bytes),
        };
        match r {
            Ok(msg) => {
                self.close_pass(ui);
                self.status(ui, &msg);
            }
            Err(e) => {
                self.pass = Some(pass);
                ui.set_text(self.ids.pass_error, &e);
            }
        }
    }

    fn do_backup(&mut self, ui: &mut Ui<Msg>, path: &str) -> Result<String, String> {
        let phrase = ui.text(self.ids.pass1);
        if phrase.chars().count() < 8 {
            return Err(String::from("The passphrase needs at least 8 characters."));
        }
        if phrase != ui.text(self.ids.pass2) {
            return Err(String::from("The two passphrases differ."));
        }
        let Some(keeper) = &self.keeper else { return Err(String::from("No access to the secret store.")) };
        let mut secrets = Vec::new();
        for c in &self.cams {
            match keeper.read(&config::secret_name(c.id)) {
                Ok(p) => secrets.push((c.id, p.as_slice().to_vec())),
                Err(e) => return Err(alloc::format!("{}'s password: {}", c.name, vibe_rt::secret::error_text(e))),
            }
        }
        let mut salt = [0u8; 16];
        let mut nonce = [0u8; 12];
        if vibe_rt::random::fill(&mut salt).is_err() || vibe_rt::random::fill(&mut nonce).is_err() {
            return Err(String::from("No randomness for the encryption."));
        }
        let file = cctv::backup::seal(&self.cams, &secrets, phrase.as_bytes(), salt, nonce, cctv::backup::ITERATIONS);
        for (_, p) in secrets.iter_mut() {
            p.fill(0);
        }
        let tmp = alloc::format!("{path}.new");
        vibe_rt::fs::write(&tmp, &file)
            .and_then(|_| vibe_rt::fs::rename(&tmp, path))
            .map_err(|e| alloc::format!("{path} could not be written ({e:?})"))?;
        Ok(alloc::format!("Backed up {} camera(s) to {path}", self.cams.len()))
    }

    fn do_restore(&mut self, ui: &mut Ui<Msg>, bytes: &[u8]) -> Result<String, String> {
        let c = cctv::backup::open(bytes, ui.text(self.ids.pass1).as_bytes()).map_err(|e| {
            String::from(match e {
                cctv::backup::Error::NotABackup => "This is not a CCTV backup.",
                cctv::backup::Error::Refused => "Wrong passphrase, or the file was changed.",
                cctv::backup::Error::Malformed => "The backup could not be read (made by a newer version?).",
            })
        })?;
        let Some(keeper) = &self.keeper else { return Err(String::from("No access to the secret store.")) };
        for (id, p) in &c.secrets {
            if c.cams.iter().any(|x| x.id == *id) {
                keeper
                    .write(&config::secret_name(*id), p)
                    .map_err(|e| alloc::format!("A password could not be stored: {}", vibe_rt::secret::error_text(e)))?;
            }
        }
        save(&c.cams).map_err(|e| alloc::format!("{} could not be written ({e:?})", config::PATH))?;
        // Passwords of cameras the backup does not have go.
        for old in &self.cams {
            if !c.cams.iter().any(|x| x.id == old.id) {
                let _ = keeper.remove(&config::secret_name(old.id));
            }
        }
        self.cams = c.cams.clone();
        self.view = None;
        self.selected = None;
        self.refresh_list(ui);
        self.start_watchers();
        Ok(alloc::format!("Restored {} camera(s)", self.cams.len()))
    }

    // ---- finding and adding cameras -------------------------------------------------------

    fn find(&mut self, ui: &mut Ui<Msg>) {
        if self.search.is_some() {
            return;
        }
        let Ok((tx, rx)) = Channel::create() else { return };
        let s = Search::new(tx);
        let s2 = s.clone();
        if thread::spawn(move || finder::run(s2)).is_err() {
            return;
        }
        let Ok(w) = self.cx.watch(&rx, signals::READABLE, |_| Msg::Found) else { return };
        self.search = Some((s, rx, w));
        self.status(ui, "Looking for cameras on the network\u{2026}");
    }

    fn on_found(&mut self, ui: &mut Ui<Msg>) {
        let Some((s, _rx, w)) = self.search.take() else { return };
        self.cx.cancel(w);
        let r = s.result.lock().take();
        match r {
            Some(Ok(found)) => {
                let new: Vec<&Found> = found.iter().filter(|f| !self.cams.iter().any(|c| c.host == f.host)).collect();
                let all: Vec<String> = found
                    .iter()
                    .map(|f| if f.hardware.is_empty() { f.host.clone() } else { alloc::format!("{} ({})", f.host, f.hardware) })
                    .collect();
                let msg = if found.is_empty() {
                    String::from("No camera answered on this network.")
                } else {
                    alloc::format!("Found: {}. {} not added yet.", all.join(", "), new.len())
                };
                self.status(ui, &msg);
                if let Some(f) = new.first() {
                    if !self.form_open {
                        self.open_form(ui);
                    }
                    if ui.text(self.ids.host).is_empty() {
                        ui.set_text(self.ids.host, &f.host);
                        ui.set_text(self.ids.name, if f.name.is_empty() { &f.hardware } else { &f.name });
                    }
                }
                ui.set_text(self.ids.found, &msg);
                self.found = found;
            }
            Some(Err(e)) => self.status(ui, &alloc::format!("Cannot search: {e}")),
            None => {}
        }
    }

    fn open_form(&mut self, ui: &mut Ui<Msg>) {
        self.stop_feeds(ui);
        self.form_open = true;
        self.editing = None;
        ui.set_text(self.ids.form_title, "Add a camera");
        for id in [self.ids.name, self.ids.host, self.ids.user, self.ids.error] {
            ui.set_text(id, "");
        }
        ui.wipe_text(self.ids.password);
        let next = self.found.iter().find(|f| !self.cams.iter().any(|c| c.host == f.host));
        if let Some(f) = next {
            ui.set_text(self.ids.host, &f.host);
            ui.set_text(self.ids.name, if f.name.is_empty() { &f.hardware } else { &f.name });
        }
        ui.set_visible(self.ids.form, true);
        ui.focus(self.ids.name);
    }

    fn close_form(&mut self, ui: &mut Ui<Msg>) {
        ui.wipe_text(self.ids.password);
        ui.set_visible(self.ids.form, false);
        self.form_open = false;
        ui.focus(self.ids.canvas);
        self.start_feeds(ui);
    }

    fn save_form(&mut self, ui: &mut Ui<Msg>) {
        let name = String::from(ui.text(self.ids.name).trim());
        let host = String::from(ui.text(self.ids.host).trim());
        let user = String::from(ui.text(self.ids.user).trim());
        let err = |ui: &mut Ui<Msg>, ids: &Ids, s: &str| ui.set_text(ids.error, s);
        if !config::valid_host(&host) {
            return err(ui, &self.ids, "The address is a host name or an IPv4 address.");
        }
        if user.is_empty() || user.contains(':') || user.contains('"') {
            return err(ui, &self.ids, "The user name is needed (no : or \").");
        }
        if let Some(k) = self.editing.filter(|&k| k < self.cams.len()) {
            let Some(keeper) = &self.keeper else {
                return err(ui, &self.ids, "No access to the secret store (start CCTV from the launcher).");
            };
            let old = self.cams[k].clone();
            let mut cam = old.clone();
            if !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control) {
                cam.name = name;
            }
            cam.host = host;
            cam.user = user;
            if !ui.text(self.ids.password).is_empty() {
                let stored = keeper.write(&config::secret_name(cam.id), ui.text(self.ids.password).as_bytes());
                ui.wipe_text(self.ids.password);
                if let Err(e) = stored {
                    return err(ui, &self.ids, &alloc::format!("The password could not be stored: {}", vibe_rt::secret::error_text(e)));
                }
            }
            self.cams[k] = cam;
            if let Err(e) = save(&self.cams) {
                self.cams[k] = old;
                return err(ui, &self.ids, &alloc::format!("{} could not be written ({e:?})", config::PATH));
            }
            self.caps.retain(|(id, _)| *id != self.cams[k].id);
            self.refresh_list(ui);
            self.close_form(ui);
            self.start_watchers();
            return;
        }
        if ui.text(self.ids.password).is_empty() {
            return err(ui, &self.ids, "The password is needed.");
        }
        if self.cams.len() >= config::MAX_CAMERAS {
            return err(ui, &self.ids, "No room for more cameras.");
        }
        let Some(keeper) = &self.keeper else {
            return err(ui, &self.ids, "No access to the secret store (start CCTV from the launcher).");
        };
        let mut cam = Camera::new(config::next_id(&self.cams));
        if !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control) {
            cam.name = name;
        }
        cam.host = host;
        cam.user = user;
        // Straight from the field into the store; then the field is wiped.
        let stored = keeper.write(&config::secret_name(cam.id), ui.text(self.ids.password).as_bytes());
        ui.wipe_text(self.ids.password);
        if let Err(e) = stored {
            return err(ui, &self.ids, &alloc::format!("The password could not be stored: {}", vibe_rt::secret::error_text(e)));
        }
        self.cams.push(cam);
        if let Err(e) = save(&self.cams) {
            let id = self.cams.pop().map(|c| c.id).unwrap_or(0);
            let _ = keeper.remove(&config::secret_name(id));
            return err(ui, &self.ids, &alloc::format!("{} could not be written ({e:?})", config::PATH));
        }
        self.view = None;
        self.refresh_list(ui);
        self.close_form(ui);
        self.start_watchers();
    }

    fn remove(&mut self, ui: &mut Ui<Msg>) {
        let Some(k) = self.target() else { return };
        self.stop_feeds(ui);
        let cam = self.cams.remove(k);
        if save(&self.cams).is_err() {
            self.cams.insert(k, cam);
            self.status(ui, "The camera list could not be written");
            return;
        }
        if let Some(keeper) = &self.keeper {
            let _ = keeper.remove(&config::secret_name(cam.id));
        }
        self.view = None;
        self.selected = None;
        self.refresh_list(ui);
        self.start_feeds(ui);
        self.start_watchers();
    }
}

impl vibe_ui::App for App {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Wake => self.on_wake(ui),
            Msg::Found => self.on_found(ui),
            Msg::Grid => self.set_view(ui, None),
            Msg::Pick(i) => {
                let view = i.checked_sub(1).filter(|&k| k < self.cams.len());
                self.set_view(ui, view);
            }
            Msg::Quality(i) => {
                let main = i == 1;
                if main != self.main && self.view.is_some() {
                    self.main = main;
                    self.fallback = None;
                    self.start_feeds(ui);
                }
            }
            Msg::Find => self.find(ui),
            Msg::Add => {
                if !self.form_open {
                    self.open_form(ui);
                }
            }
            Msg::Remove => self.ask_remove(ui),
            Msg::RemoveAnswer(a) => {
                if a == Some(0) {
                    self.remove(ui);
                } else {
                    self.start_feeds(ui);
                    self.start_watchers();
                }
            }
            Msg::Backup => self.ask_backup(ui),
            Msg::BackupPath(p) => match p {
                Some(p) => self.open_pass(ui, Pass::Backup(p)),
                None => self.start_feeds(ui),
            },
            Msg::Restore => self.ask_restore(ui),
            Msg::RestorePath(p) => match p.map(|p| (vibe_rt::fs::read(&p), p)) {
                Some((Ok(b), p)) if b.len() <= 1 << 20 => self.open_pass(ui, Pass::Restore(p, b)),
                Some((Ok(_), _)) => {
                    self.status(ui, "That file is too large to be a CCTV backup");
                    self.start_feeds(ui);
                }
                Some((Err(e), p)) => {
                    self.status(ui, &alloc::format!("{p} could not be read ({e:?})"));
                    self.start_feeds(ui);
                }
                None => self.start_feeds(ui),
            },
            Msg::PassOk => self.pass_ok(ui),
            Msg::PtzWake => self.on_ptz(ui),
            Msg::Preset(i) => {
                if let Some(t) = i.checked_sub(1).and_then(|i| self.ptz.as_ref()?.presets.get(i)).map(|p| p.token.clone()) {
                    self.ptz_send(Cmd::Goto(t));
                }
                ui.set_selected(self.ids.presets, Some(0));
            }
            Msg::PassCancel => self.close_pass(ui),
            Msg::Dialog(m) => self.dialogs.update(ui, m),
            Msg::Save => self.save_form(ui),
            Msg::Cancel => self.close_form(ui),
            Msg::VideoSupport(ok) => {
                self.zero_copy = Some(ok);
                if !ok {
                    self.status(ui, "This display has no video plane: CCTV needs a Raspberry Pi");
                } else {
                    self.start_feeds(ui);
                    self.start_watchers();
                }
            }
            Msg::Canvas(CanvasEvent::Resized(_)) => {
                self.drawn = None;
                self.redraw(ui);
                self.show(ui);
            }
            Msg::CapsWake => self.on_caps(ui),
            Msg::MotionWake => self.on_motion(ui),
            Msg::Note => self.on_note(ui),
            Msg::Snapshot => self.snapshot(ui),
            Msg::Panel => self.toggle_panel(ui),
            Msg::Sound => self.toggle_sound(ui),
            Msg::Edit => self.edit_form(ui),
            Msg::Kiosk => self.toggle_kiosk(ui),
            Msg::NameOk => self.close_name(ui, true),
            Msg::NameCancel => self.close_name(ui, false),
            Msg::Settings(st) => {
                self.desk_sound = (st.sound_output, st.volume);
                self.apply_sound(ui);
            }
            // The pan/tilt panel takes presses on it first.
            Msg::Canvas(CanvasEvent::PointerDown { pos, button, .. }) if self.panel_layout(ui).is_some_and(|l| l.frame.contains(pos)) => {
                let Some(l) = self.panel_layout(ui) else { return };
                let hit = panel::hit(&l, pos);
                if button == MouseButton::Right {
                    // Right-click on a preset: arm its removal (a second click confirms).
                    if let Some(panel::Hit::Preset(k)) = hit {
                        self.confirm = Some(k);
                        self.redraw(ui);
                    }
                    return;
                }
                if button != MouseButton::Left {
                    return;
                }
                let confirm = self.confirm.take();
                match hit {
                    Some(panel::Hit::Header) => self.panel_drag = Some(Point::new(pos.x - l.frame.x, pos.y - l.frame.y)),
                    Some(panel::Hit::Hide) => {
                        self.panel_shown = false;
                        self.prefs_dirty = true;
                        self.status(ui, "Pan/tilt panel hidden: P or the toolbar's menu icon shows it");
                    }
                    Some(panel::Hit::Dir(x, y)) => self.ptz_move(ui, x, y),
                    Some(panel::Hit::Stop) => {
                        self.ptz_send(Cmd::Stop);
                    }
                    Some(panel::Hit::Slower) => self.ptz_speed(ui, -10),
                    Some(panel::Hit::Faster) => self.ptz_speed(ui, 10),
                    Some(panel::Hit::Preset(k)) if confirm == Some(k) => {
                        if let Some(t) = self.ptz.as_ref().and_then(|r| r.presets.get(k)).map(|p| p.token.clone()) {
                            self.ptz_send(Cmd::Remove(t));
                            self.ptz_busy = true;
                        }
                    }
                    Some(panel::Hit::Preset(k)) => self.ptz_goto(ui, k),
                    Some(panel::Hit::Save) => self.open_name(ui),
                    None => {}
                }
                self.redraw(ui);
            }
            Msg::Canvas(CanvasEvent::PointerMove { pos, dragging: true }) if self.panel_drag.is_some() => {
                if let Some(off) = self.panel_drag {
                    self.panel_at = Some(Point::new(pos.x - off.x, pos.y - off.y));
                    self.redraw(ui);
                }
            }
            Msg::Canvas(CanvasEvent::PointerUp { .. }) => {
                if self.panel_drag.take().is_some() {
                    self.prefs_dirty = true;
                }
                self.pan_drag = None;
                self.ptz_release(ui);
            }
            Msg::Canvas(CanvasEvent::PointerMove { pos, dragging: true }) if self.pan_drag.is_some() => {
                // Dragging the zoomed picture.
                if let (Some((start, c0)), Some(p)) = (self.pan_drag, self.places(ui).first().and_then(|(_, p)| *p)) {
                    let dx = (pos.x - start.x) as f32 / p.w.max(1) as f32 / self.zoom;
                    let dy = (pos.y - start.y) as f32 / p.h.max(1) as f32 / self.zoom;
                    self.zoom_c = (c0.0 - dx, c0.1 - dy);
                    self.clamp_zoom();
                    self.show(ui);
                }
            }
            Msg::Canvas(CanvasEvent::Scroll { dy, .. }) if self.view.is_some() => {
                // The wheel zooms about the point under the pointer.
                let c = ui.rect(self.ids.canvas);
                let at = ui.pointer().and_then(|p| self.pic_point(ui, Point::new(p.x - c.x, p.y - c.y))).unwrap_or(self.zoom_c);
                self.zoom_by(ui, if dy < 0 { 1.25 } else { 0.8 }, at);
            }
            Msg::Canvas(CanvasEvent::PointerDown { pos, button: MouseButton::Right, .. }) if self.view.is_some() => {
                // Right-click on the picture: turn the camera towards that point.
                if let Some((fx, fy)) = self.pic_point(ui, pos)
                    && self.ptz.as_ref().is_some_and(|r| r.ready)
                {
                    self.ptz_send(Cmd::Center(fx - 0.5, fy - 0.5));
                    self.status(ui, "Turning towards that point\u{2026}");
                }
            }
            Msg::Canvas(CanvasEvent::PointerDown { pos, button: MouseButton::Left, .. }) => {
                if self.help || self.confirm.is_some() {
                    self.help = false;
                    self.confirm = None;
                    self.redraw(ui);
                }
                let now = self.cx.now_ms();
                let double = self
                    .last_press
                    .is_some_and(|(t, p)| now - t <= 400 && (p.x - pos.x).abs() <= 8 && (p.y - pos.y).abs() <= 8);
                self.last_press = if double { None } else { Some((now, pos)) };
                if self.view.is_some() && self.zoom > 1.0 && self.pic_point(ui, pos).is_some() {
                    self.pan_drag = Some((pos, self.zoom_c));
                }
                let tile = self.tile_at(ui, pos);
                match (double, tile) {
                    // In the grid: a click selects a tile, a double click enlarges it.
                    (false, Some(k)) => self.select(ui, Some(k)),
                    (true, Some(k)) => self.set_view(ui, Some(k)),
                    // One camera: a double click fills the screen.
                    (true, None) => {
                        let on = !self.cx.fullscreen();
                        self.cx.set_fullscreen(on);
                    }
                    (false, None) => {}
                }
            }
            Msg::Canvas(CanvasEvent::KeyDown { key, mods }) => self.key(ui, key, mods),
            Msg::Canvas(CanvasEvent::KeyUp { key: Key::Left | Key::Right | Key::Up | Key::Down, .. }) => self.ptz_release(ui),
            // S opens the name card when released: pressed, its letter would land in the field.
            Msg::Canvas(CanvasEvent::KeyUp { key: Key::Char('s') | Key::Char('S'), .. }) if self.view.is_some() && !self.naming => {
                self.open_name(ui)
            }
            Msg::Canvas(_) => {}
            Msg::Tick => {
                // Replaced pictures still held go back after their time even with no new one.
                self.on_wake(ui);
                self.save_prefs();
                self.motion_expire(ui);
                self.ticks = self.ticks.wrapping_add(1);
                if self.ticks.is_multiple_of(30) {
                    self.probe_caps();
                }
                if let Some((s, _, _)) = &self.search {
                    use core::sync::atomic::Ordering;
                    let text = alloc::format!(
                        "Looking for cameras\u{2026} {}% ({} found)",
                        s.progress.load(Ordering::Relaxed),
                        s.so_far.load(Ordering::Relaxed)
                    );
                    self.status(ui, &text);
                    ui.set_text(self.ids.found, &text);
                }
            }
        }
    }
}

/// One I420 picture (`w x h`, the decoder's layout) to JPEG with the VideoCore's encoder.
fn encode_jpeg(media: &Handle, pixels: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    use vibe_rt::vcodec::Codec;
    let mut c = Codec::new(media, "ril.image_encode", vibe_mmal::encoding::JPEG, w, h, 1, 0).map_err(|e| alloc::format!("{e:?}"))?;
    let mut sent = false;
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = Instant::now();
    while Instant::now() < deadline {
        if !sent && c.can_send() {
            c.send(0, vibe_mmal::flag::EOS, |buf| {
                let n = pixels.len().min(buf.len());
                buf[..n].copy_from_slice(&pixels[..n]);
                n
            })
            .map_err(|e| alloc::format!("{e:?}"))?;
            sent = true;
            continue;
        }
        // The encoder does not always mark the end: done once nothing came for half a second.
        if sent && !out.is_empty() && last.elapsed() > Duration::from_millis(500) {
            break;
        }
        if let Some(p) = c.poll(Duration::from_millis(100)).map_err(|e| alloc::format!("{e:?}"))? {
            last = Instant::now();
            out.extend_from_slice(c.pixels(&p));
            let eos = p.flags & vibe_mmal::flag::EOS != 0;
            c.recycle(p).map_err(|e| alloc::format!("{e:?}"))?;
            if eos {
                break;
            }
        }
    }
    if out.is_empty() {
        return Err(String::from("the encoder gave nothing"));
    }
    Ok(out)
}

/// One I420 picture (`w x h`, the decoder's layout) as a 32-bit BMP (top-down rows).
fn to_bmp(pixels: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    let (stride, rows) = (w.next_multiple_of(32), h.next_multiple_of(16));
    let pic = vibe_gfx::yuv::I420::from_buffer(pixels, w, h, stride, rows)?;
    let mut surf = vibe_gfx::Surface::new(w as i32, h as i32);
    vibe_gfx::yuv::draw_i420(&mut surf.canvas(), Rect::new(0, 0, w as i32, h as i32), &pic);
    let body = (w * h * 4) as usize;
    let mut out = Vec::with_capacity(54 + body);
    let le32 = |v: u32| v.to_le_bytes();
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&le32(54 + body as u32));
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&le32(54));
    out.extend_from_slice(&le32(40));
    out.extend_from_slice(&le32(w));
    out.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for p in surf.pixels() {
        out.extend_from_slice(&(p | 0xff00_0000).to_le_bytes()); // B G R A in memory
    }
    Some(out)
}
