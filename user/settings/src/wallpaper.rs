//! The Appearance page's Wallpaper card: the built-in wallpapers and the pictures in
//! [`vibe_proto::WALLPAPER_DIR`] as thumbnails (click one to use it), "Add picture…" (a PNG or JPEG copied
//! into that folder), "Remove" (a picture, after asking) and the slideshow interval. Like every
//! other control here it only shows what the compositor reports and sends `SetSetting`.
//!
//! A picture's thumbnail is made on a worker thread (decoding a 4K photo takes seconds on a
//! Raspberry Pi), one at a time, and kept in `WALLPAPER_DIR/.thumbs/NAME.thumb` with the
//! picture's size and modification time, so the next visit shows it at once. Dot-files are
//! never wallpapers ([`vibe_proto::wallpaper_picture`]), so the cache stays out of the list
//! and of the slideshow.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_app::dialogs::{Dialogs, FileDialog, MessageBox};
use vibe_app::{Context, Setting, Settings};
use vibe_gfx::{BlitMode, Point, Rect, Size, Surface};
use vibe_proto::{WALLPAPER_DIR, WALLPAPER_MINUTES};
use vibe_rt::fs;
use vibe_rt::thread::{self, JoinHandle};
use vibe_ui::*;

use crate::Msg;

/// Thumbnail slots (built-in ones first, then pictures by name).
pub const SLOTS: usize = 16;
const PER_ROW: usize = 4;
/// A tile's height (logical px); its width follows the card, up to [`TILE_MAX_W`].
const TILE_H: i32 = 72;
const TILE_MAX_W: i32 = 160;
/// Thumbnails are made at this size and scaled to the tile when drawn.
const THUMB: Size = Size { w: 320, h: 180 };
/// Pictures larger than this are refused when added (a 16-bit 6016 × 3384 PNG is ~60 MiB).
const MAX_FILE: u64 = 96 << 20;
const THUMBS_DIR: &str = "/data/wallpapers/.thumbs";

#[derive(Clone)]
pub enum WallMsg {
    Tile(usize, CanvasEvent),
    Add,
    Added(Option<String>),
    Remove,
    RemoveAnswer(Option<usize>),
    Interval(usize),
    ThumbDone,
}

fn tile_ev<const I: usize>(e: CanvasEvent) -> Msg {
    Msg::Wall(WallMsg::Tile(I, e))
}

const TILE_EV: [fn(CanvasEvent) -> Msg; SLOTS] = [
    tile_ev::<0>,
    tile_ev::<1>,
    tile_ev::<2>,
    tile_ev::<3>,
    tile_ev::<4>,
    tile_ev::<5>,
    tile_ev::<6>,
    tile_ev::<7>,
    tile_ev::<8>,
    tile_ev::<9>,
    tile_ev::<10>,
    tile_ev::<11>,
    tile_ev::<12>,
    tile_ev::<13>,
    tile_ev::<14>,
    tile_ev::<15>,
];

fn added(p: Option<String>) -> Msg {
    Msg::Wall(WallMsg::Added(p))
}

fn remove_answer(a: Option<usize>) -> Msg {
    Msg::Wall(WallMsg::RemoveAnswer(a))
}

#[derive(Default)]
pub struct WallIds {
    pub rows: [WidgetId; SLOTS / PER_ROW],
    pub cells: [WidgetId; SLOTS],
    pub tiles: [WidgetId; SLOTS],
    pub labels: [WidgetId; SLOTS],
    pub name: WidgetId,
    pub remove: WidgetId,
    pub more: WidgetId,
    pub interval: WidgetId,
}

/// "Every 15 minutes".
fn interval_text(m: u16) -> String {
    match m {
        0 => String::from("Never"),
        1 => String::from("Every minute"),
        60 => String::from("Every hour"),
        m if m % 60 == 0 => format!("Every {} hours", m / 60),
        m => format!("Every {m} minutes"),
    }
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut WallIds, s: &Settings) {
    b.card().spacing(12).children(|b| {
        b.row().spacing(12).align_items(Align::Center).children(|b| {
            b.heading("Wallpaper").fill();
            b.button("Remove")
                .enabled(false)
                .on_click(Msg::Wall(WallMsg::Remove))
                .bind(&mut ids.remove);
            b.button("Add picture\u{2026}").on_click(Msg::Wall(WallMsg::Add));
        });
        for r in 0..SLOTS / PER_ROW {
            ids.rows[r] = b.row().spacing(12).visible(r == 0).children(|b| {
                for i in r * PER_ROW..(r + 1) * PER_ROW {
                    ids.cells[i] = b
                        .column()
                        .spacing(4)
                        .fill()
                        .max_width(TILE_MAX_W)
                        .align_items(Align::Center)
                        .children(|b| {
                            b.canvas(Color::TRANSPARENT)
                                .visible(false)
                                .height(TILE_H)
                                .align(Align::Stretch)
                                .focusable()
                                .cursor(CursorShape::Pointer)
                                .on_event(TILE_EV[i])
                                .bind(&mut ids.tiles[i]);
                            b.caption("").bind(&mut ids.labels[i]);
                        });
                }
            });
        }
        b.caption("").wrap().visible(false).bind(&mut ids.more);
        b.caption("").wrap().bind(&mut ids.name);
        let names: Vec<String> = WALLPAPER_MINUTES.iter().map(|&m| interval_text(m)).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        crate::pages::setting_row(
            b,
            "Change wallpaper",
            "Moves through your pictures (without any, the built-in wallpapers) in name order.",
            |b| {
                let k = WALLPAPER_MINUTES.iter().position(|&m| m == s.wallpaper_minutes).unwrap_or(0);
                b.dropdown(&refs, k)
                    .on_select(|i| Msg::Wall(WallMsg::Interval(i)))
                    .bind(&mut ids.interval);
            },
        );
    });
}

/// One tile's wallpaper.
struct Entry {
    /// The setting's value: a built-in id or a picture's path.
    name: String,
    title: String,
    /// Pictures: the file's size and modification time (the thumbnail cache's key).
    size: u64,
    mtime: u64,
    /// At [`THUMB`] size (`None`: being made, or the picture cannot be read).
    thumb: Option<Surface<'static>>,
    /// The picture could not be read.
    broken: bool,
    /// `thumb` scaled to the tile as last drawn.
    fitted: Option<Surface<'static>>,
}

pub struct WallPage {
    ids: WallIds,
    entries: Vec<Entry>,
    /// Pictures beyond the slots (shown by count only).
    hidden: usize,
    selected: String,
    minutes: u16,
    dark: bool,
    hover: [bool; SLOTS],
    focus: [bool; SLOTS],
    /// The thumbnail being made: its entry's name and the worker.
    job: Option<(String, JoinHandle<Option<Surface<'static>>>)>,
    /// The built-in wallpaper shown when the current one is removed.
    default: &'static str,
    /// A resource reduced to `MEDIA`: JPEG pictures' thumbnails come from the VideoCore.
    media: Option<vibe_rt::Handle>,
}

/// The cache file of picture `file`.
fn thumb_path(file: &str) -> String {
    format!("{THUMBS_DIR}/{file}.thumb")
}

const THUMB_MAGIC: &[u8; 4] = b"VWT1";

fn read_thumb(file: &str, size: u64, mtime: u64) -> Option<Surface<'static>> {
    let b = fs::read(&thumb_path(file)).ok()?;
    let n = THUMB.w as usize * THUMB.h as usize;
    if b.len() != 20 + 4 * n || &b[..4] != THUMB_MAGIC {
        return None;
    }
    let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    if u64_at(4) != size || u64_at(12) != mtime {
        return None;
    }
    let mut s = Surface::new(THUMB.w, THUMB.h);
    for (p, c) in s.pixels_mut().iter_mut().zip(b[20..].as_chunks::<4>().0) {
        *p = u32::from_le_bytes(*c);
    }
    Some(s)
}

fn write_thumb(file: &str, size: u64, mtime: u64, s: &Surface<'_>) {
    let mut b = Vec::with_capacity(20 + 4 * s.pixels().len());
    b.extend_from_slice(THUMB_MAGIC);
    b.extend_from_slice(&size.to_le_bytes());
    b.extend_from_slice(&mtime.to_le_bytes());
    for p in s.pixels() {
        b.extend_from_slice(&p.to_le_bytes());
    }
    let _ = fs::create_dir(THUMBS_DIR);
    let tmp = format!("{THUMBS_DIR}/.{file}.tmp");
    if fs::write(&tmp, &b).is_ok() && fs::rename(&tmp, &thumb_path(file)).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Worker: a picture's thumbnail, written to the cache.
fn make_thumb(path: String, size: u64, mtime: u64, media: Option<vibe_rt::Handle>) -> Option<Surface<'static>> {
    if size > MAX_FILE {
        return None;
    }
    let data = fs::read(&path).ok()?;
    let s = if vibe_brand::wallpapers::is_jpeg(&data) {
        let (l, px) = vibe_rt::vcodec::decode_jpeg(&media?, &data, vibe_brand::wallpapers::MAX_PICTURE_PIXELS).ok()?;
        vibe_brand::wallpapers::picture_i420(&px, l.width, l.height, l.stride, l.rows, THUMB)?
    } else {
        vibe_brand::wallpapers::picture(&data, THUMB).ok()?
    };
    if let Some(file) = vibe_proto::wallpaper_picture(&path) {
        write_thumb(file, size, mtime, &s);
    }
    Some(s)
}

/// The pictures in the wallpaper folder: `(path, size, mtime)`, by name.
fn pictures() -> Vec<(String, u64, u64)> {
    let mut v: Vec<(String, u64, u64)> = match fs::read_dir(WALLPAPER_DIR) {
        Ok(d) => d
            .flatten()
            .filter(|e| e.is_file())
            .map(|e| (format!("{WALLPAPER_DIR}/{}", e.name), e.size, e.mtime))
            .filter(|(p, _, _)| vibe_proto::wallpaper_ok(p))
            .collect(),
        Err(_) => Vec::new(),
    };
    v.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then(a.0.cmp(&b.0)));
    v
}

/// `text` cut to `max` characters with an ellipsis.
fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max - 1).collect();
    s.push('\u{2026}');
    s
}

impl WallPage {
    /// `identity`: the board's, whose wallpaper is the default (as the compositor's); `media`:
    /// the VideoCore's codecs for JPEG thumbnails (the Pi only).
    pub fn new(ids: WallIds, identity: Option<vibe_brand::Identity>, media: Option<vibe_rt::Handle>) -> WallPage {
        WallPage {
            media,
            ids,
            entries: Vec::new(),
            hidden: 0,
            selected: String::new(),
            minutes: 0,
            dark: false,
            hover: [false; SLOTS],
            focus: [false; SLOTS],
            job: None,
            default: identity.map_or(vibe_proto::BUILTIN_WALLPAPERS[0], |i| i.wallpaper()),
        }
    }

    fn builtin_thumb(&self, id: &str) -> Surface<'static> {
        let fonts = vibe_app::fonts().ok();
        let mut cache = vibe_gfx::GlyphCache::new(256 << 10);
        match fonts {
            Some(f) => {
                let mut bf = vibe_brand::Fonts {
                    sans: f.ui,
                    mono: f.mono,
                    cache: &mut cache,
                };
                vibe_brand::wallpapers::render_builtin(id, THUMB, self.dark, &mut bf)
            }
            None => {
                let mut s = Surface::new(THUMB.w, THUMB.h);
                s.pixels_mut().fill(0xff20_2020);
                s
            }
        }
    }

    /// Re-reads the folder: tiles for the built-in wallpapers and the pictures, cached
    /// thumbnails at once, the others made one after another.
    pub fn refresh(&mut self, ui: &mut Ui<Msg>, cx: &Context<Msg>) {
        let mut old: Vec<Entry> = core::mem::take(&mut self.entries);
        let mut next = Vec::new();
        for id in vibe_proto::BUILTIN_WALLPAPERS {
            let thumb = match old.iter_mut().find(|e| e.name == id) {
                Some(e) => e.thumb.take(),
                None => None,
            };
            let thumb = thumb.or_else(|| Some(self.builtin_thumb(id)));
            next.push(Entry {
                name: id.to_string(),
                title: vibe_brand::wallpapers::title(id),
                size: 0,
                mtime: 0,
                thumb,
                broken: false,
                fitted: None,
            });
        }
        let pics = pictures();
        let room = SLOTS - next.len();
        self.hidden = pics.len().saturating_sub(room);
        for (path, size, mtime) in pics.into_iter().take(room) {
            let kept = old
                .iter_mut()
                .find(|e| e.name == path && e.size == size && e.mtime == mtime)
                .map(|e| (e.thumb.take(), e.broken));
            let (thumb, broken) = match kept {
                Some(k) => k,
                None => {
                    let file = vibe_proto::wallpaper_picture(&path).unwrap_or("");
                    (read_thumb(file, size, mtime), false)
                }
            };
            next.push(Entry {
                title: vibe_brand::wallpapers::title(&path),
                name: path,
                size,
                mtime,
                thumb,
                broken,
                fitted: None,
            });
        }
        self.entries = next;
        for i in 0..SLOTS {
            let e = self.entries.get(i);
            // The cell stays (an even share of its row), its contents come and go.
            ui.set_visible(self.ids.tiles[i], e.is_some());
            ui.set_visible(self.ids.labels[i], e.is_some());
            if let Some(e) = e {
                ui.set_text(self.ids.labels[i], &short(&e.title, 18));
            }
        }
        for r in 0..SLOTS / PER_ROW {
            ui.set_visible(self.ids.rows[r], r * PER_ROW < self.entries.len());
        }
        ui.set_visible(self.ids.more, self.hidden > 0);
        if self.hidden > 0 {
            ui.set_text(
                self.ids.more,
                &format!(
                    "{} more picture{} in {} {} part of the slideshow.",
                    self.hidden,
                    if self.hidden == 1 { "" } else { "s" },
                    WALLPAPER_DIR,
                    if self.hidden == 1 { "is" } else { "are" }
                ),
            );
        }
        self.show_selection(ui);
        self.next_thumb(cx);
        self.redraw(ui);
    }

    /// Starts making the next missing thumbnail, if none is being made.
    fn next_thumb(&mut self, cx: &Context<Msg>) {
        if self.job.is_some() {
            return;
        }
        let Some(e) = self.entries.iter().find(|e| e.thumb.is_none() && !e.broken) else { return };
        let (path, size, mtime) = (e.name.clone(), e.size, e.mtime);
        let p = path.clone();
        let media = self.media.as_ref().and_then(|h| h.duplicate(vibe_rt::abi::rights::BASIC | vibe_rt::abi::rights::MEDIA).ok());
        let Ok(j) = thread::Builder::new().spawn(move || make_thumb(p, size, mtime, media)) else {
            return;
        };
        if cx.watch_once(&j, vibe_rt::abi::signals::TERMINATED, |_| Msg::Wall(WallMsg::ThumbDone)).is_ok() {
            self.job = Some((path, j));
        }
    }

    /// Shows what the compositor reports.
    pub fn apply(&mut self, ui: &mut Ui<Msg>, cx: &Context<Msg>, s: &Settings) {
        let theme = s.dark != self.dark;
        self.dark = s.dark;
        if theme {
            // Lagoon and Ember have a light and a dark version.
            for i in 0..self.entries.len() {
                let name = &self.entries[i].name;
                if vibe_proto::wallpaper_picture(name).is_none() && vibe_brand::wallpapers::follows_theme(name) {
                    let t = self.builtin_thumb(&self.entries[i].name.clone());
                    let e = &mut self.entries[i];
                    e.thumb = Some(t);
                    e.fitted = None;
                }
            }
        }
        if s.wallpaper_minutes != self.minutes || self.entries.is_empty() {
            self.minutes = s.wallpaper_minutes;
            let k = WALLPAPER_MINUTES
                .iter()
                .position(|&m| m >= s.wallpaper_minutes)
                .unwrap_or(WALLPAPER_MINUTES.len() - 1);
            ui.set_selected(self.ids.interval, Some(k));
        }
        let moved = s.wallpaper != self.selected;
        self.selected = s.wallpaper.clone();
        if self.entries.is_empty() || (moved && !self.entries.iter().any(|e| e.name == s.wallpaper)) {
            self.refresh(ui, cx);
        } else {
            self.show_selection(ui);
            self.redraw(ui);
        }
    }

    fn show_selection(&mut self, ui: &mut Ui<Msg>) {
        let picture = vibe_proto::wallpaper_picture(&self.selected).is_some();
        ui.set_enabled(self.ids.remove, picture);
        let title = vibe_brand::wallpapers::title(&self.selected);
        let text = if picture {
            format!("{title} \u{2014} a picture in {WALLPAPER_DIR}.")
        } else if self.selected.is_empty() {
            String::new()
        } else {
            format!("{title} \u{2014} built in.")
        };
        ui.set_text(self.ids.name, &text);
    }

    fn redraw(&mut self, ui: &mut Ui<Msg>) {
        for i in 0..self.entries.len().min(SLOTS) {
            self.draw_tile(ui, i);
        }
    }

    fn draw_tile(&mut self, ui: &mut Ui<Msg>, i: usize) {
        let selected = self.entries[i].name == self.selected;
        let (hover, focused) = (self.hover[i], self.focus[i]);
        let e = &mut self.entries[i];
        ui.draw_canvas(self.ids.tiles[i], |d| {
            let k = d.theme.scale;
            let host = d.theme.colors;
            let s = d.canvas.size();
            d.canvas.clear(host.surface);
            let m = k.px(4);
            let r = Rect::new(m, m, s.w - 2 * m, s.h - 2 * m);
            if r.w < 8 || r.h < 8 {
                return;
            }
            let radius = k.pxf(8.0);
            match &e.thumb {
                Some(t) => {
                    if e.fitted.as_ref().is_none_or(|f| f.size() != Size::new(r.w, r.h)) {
                        e.fitted = Some(vibe_gfx::resample::cover(&t.view(), Size::new(r.w, r.h)));
                    }
                    if let Some(f) = &e.fitted {
                        d.canvas.blit(&f.view(), Rect::new(0, 0, r.w, r.h), Point::new(r.x, r.y), BlitMode::Copy);
                    }
                }
                None => {
                    d.canvas.fill_rect(r, host.control);
                    let label = if e.broken { "Cannot be read" } else { "Loading\u{2026}" };
                    let style = vibe_gfx::TextStyle::new(d.theme.fonts.ui, k.pxf(11.0), host.text_dim);
                    let w = vibe_gfx::measure(&style, label);
                    vibe_gfx::draw_text_at(
                        &mut d.canvas,
                        d.glyphs,
                        &style,
                        (r.x + (r.w - w as i32) / 2) as f32,
                        r.y + r.h / 2 + k.px(4),
                        label,
                    );
                }
            }
            // Rounded corners: a ring in the card's colour hides what is outside.
            d.canvas.stroke_rounded_rect(r.outset(m), radius + k.pxf(4.0), k.pxf(8.0), host.surface);
            let l = k.line();
            d.canvas.stroke_rounded_rect(r, radius, l as f32, host.border);
            let ring = Rect::new(l, l, s.w - 2 * l, s.h - 2 * l);
            if selected {
                d.canvas.stroke_rounded_rect(ring, radius + k.pxf(3.0), k.pxf(2.5), host.accent);
            } else if hover {
                d.canvas.stroke_rounded_rect(ring, radius + k.pxf(3.0), k.pxf(1.5), host.border_strong);
            }
            if focused && !selected {
                d.canvas.stroke_rounded_rect(ring, radius + k.pxf(3.0), k.pxf(2.0), host.accent_soft);
            } else if focused {
                d.canvas.stroke_rounded_rect(Rect::new(0, 0, s.w, s.h), radius + k.pxf(4.0), l as f32, host.accent_soft);
            }
        });
    }

    fn choose(&mut self, cx: &Context<Msg>, i: usize) {
        if let Some(e) = self.entries.get(i)
            && e.name != self.selected
            && !e.broken
        {
            vibe_rt::println!("settings: wallpaper {} requested", e.name);
            cx.set_setting(Setting::Wallpaper(e.name.clone()));
        }
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, dialogs: &mut Dialogs<Msg>, cx: &Context<Msg>, m: WallMsg) {
        match m {
            WallMsg::Tile(i, ev) => match ev {
                CanvasEvent::Resized(_) => {
                    if i < self.entries.len() {
                        self.draw_tile(ui, i);
                    }
                }
                CanvasEvent::PointerMove { .. } if !self.hover[i] => {
                    self.hover[i] = true;
                    self.draw_tile(ui, i);
                }
                CanvasEvent::PointerLeave => {
                    self.hover[i] = false;
                    if i < self.entries.len() {
                        self.draw_tile(ui, i);
                    }
                }
                CanvasEvent::PointerUp { .. } => self.choose(cx, i),
                CanvasEvent::Focus(on) => {
                    self.focus[i] = on;
                    if i < self.entries.len() {
                        self.draw_tile(ui, i);
                    }
                }
                CanvasEvent::KeyDown { key, .. } => match key {
                    Key::Enter | Key::Char(' ') => self.choose(cx, i),
                    Key::Left if i > 0 => ui.focus(self.ids.tiles[i - 1]),
                    Key::Right if i + 1 < self.entries.len() => ui.focus(self.ids.tiles[i + 1]),
                    Key::Up if i >= PER_ROW => ui.focus(self.ids.tiles[i - PER_ROW]),
                    Key::Down if i + PER_ROW < self.entries.len() => ui.focus(self.ids.tiles[i + PER_ROW]),
                    _ => {}
                },
                _ => {}
            },
            WallMsg::ThumbDone => {
                if let Some((path, j)) = self.job.take() {
                    let thumb = j.join().ok().flatten();
                    if let Some(k) = self.entries.iter().position(|e| e.name == path) {
                        let e = &mut self.entries[k];
                        e.broken = thumb.is_none();
                        e.thumb = thumb;
                        e.fitted = None;
                        if e.broken {
                            vibe_rt::println!("settings: wallpaper {} cannot be read", path);
                        }
                        self.draw_tile(ui, k);
                    }
                }
                self.next_thumb(cx);
            }
            WallMsg::Add => dialogs.file(
                ui,
                FileDialog::open().title("Add a wallpaper picture").filter("Pictures (PNG, JPEG)", &["png", "jpg", "jpeg"]),
                added,
            ),
            WallMsg::Added(None) => {}
            WallMsg::Added(Some(path)) => match add_picture(&path) {
                Ok(dest) => {
                    vibe_rt::println!("settings: wallpaper picture {} added as {}", path, dest);
                    self.refresh(ui, cx);
                    cx.set_setting(Setting::Wallpaper(dest));
                }
                Err(why) => {
                    vibe_rt::println!("settings: wallpaper picture {} refused: {}", path, why);
                    dialogs.message(
                        ui,
                        MessageBox::new("This picture cannot be used", &why).icon(Icon::Warning).button("OK"),
                        |_| Msg::Wall(WallMsg::RemoveAnswer(None)),
                    );
                }
            },
            WallMsg::Remove => {
                if vibe_proto::wallpaper_picture(&self.selected).is_some() {
                    let title = vibe_brand::wallpapers::title(&self.selected);
                    dialogs.message(
                        ui,
                        MessageBox::new(
                            "Remove this wallpaper?",
                            &format!("\u{201c}{title}\u{201d} is deleted from {WALLPAPER_DIR}."),
                        )
                        .icon(Icon::Warning)
                        .destructive("Remove")
                        .cancel("Cancel"),
                        remove_answer,
                    );
                }
            }
            WallMsg::RemoveAnswer(Some(0)) => {
                let path = self.selected.clone();
                if let Some(file) = vibe_proto::wallpaper_picture(&path) {
                    // The desktop shows the default first, so it never tries the gone file.
                    cx.set_setting(Setting::Wallpaper(String::from(self.default)));
                    match fs::remove_file(&path) {
                        Ok(()) => vibe_rt::println!("settings: wallpaper picture {} removed", path),
                        Err(e) => vibe_rt::println!("settings: cannot remove {}: {:?}", path, e),
                    }
                    let _ = fs::remove_file(&thumb_path(file));
                    self.refresh(ui, cx);
                }
            }
            WallMsg::RemoveAnswer(_) => {}
            WallMsg::Interval(i) => {
                if let Some(&m) = WALLPAPER_MINUTES.get(i)
                    && m != self.minutes
                {
                    vibe_rt::println!("settings: wallpaper interval {} min requested", m);
                    cx.set_setting(Setting::WallpaperMinutes(m));
                }
            }
        }
    }
}

/// Copies the PNG or JPEG at `src` into the wallpaper folder (if it is not there already): checked
/// first, written whole under a temporary name, then renamed. Returns its new path.
fn add_picture(src: &str) -> Result<String, String> {
    if vibe_proto::wallpaper_picture(src).is_some() {
        return Ok(src.to_string());
    }
    let len = fs::metadata(src).map_err(|e| format!("It cannot be read ({}).", vibe_app::dialogs::describe(e)))?.len();
    if len > MAX_FILE {
        return Err(format!("It is {} MiB; pictures up to {} MiB can be used.", len >> 20, MAX_FILE >> 20));
    }
    let data = fs::read(src).map_err(|e| format!("It cannot be read ({}).", vibe_app::dialogs::describe(e)))?;
    // JPEG pictures are decoded by the Raspberry Pi's VideoCore (checked here by their header:
    // the size); PNG ones by us.
    let (w, h, ext) = if vibe_brand::wallpapers::is_jpeg(&data) {
        let (w, h) = vibe_rt::vcodec::jpeg_size(&data).ok_or_else(|| String::from("It is not a picture this system can show: a damaged JPEG."))?;
        (w, h, "jpg")
    } else {
        let info = vibe_png::read_info(&data).map_err(|e| format!("It is not a picture this system can show: {e}."))?;
        (info.width, info.height, "png")
    };
    if w as u64 * h as u64 > vibe_brand::wallpapers::MAX_PICTURE_PIXELS {
        return Err(format!("It is {} \u{d7} {} pixels, larger than wallpapers can be.", w, h));
    }
    // Its file name, made into a valid wallpaper name.
    let base = src.rsplit('/').next().unwrap_or("picture");
    let lower = base.to_ascii_lowercase();
    let cut = [".png", ".jpg", ".jpeg"].iter().find(|e| lower.ends_with(*e)).map_or(0, |e| e.len());
    let stem = base.get(..base.len() - cut).unwrap_or(base);
    let mut stem: String = stem.trim_start_matches('.').chars().filter(|c| !c.is_control() && *c != '/').collect();
    if stem.is_empty() {
        stem = String::from("picture");
    }
    let max_stem = vibe_proto::MAX_WALLPAPER_NAME - WALLPAPER_DIR.len() - 1 - 4 - 5;
    while stem.len() > max_stem {
        stem.pop();
    }
    let _ = fs::create_dir(WALLPAPER_DIR);
    for n in 1..100 {
        let dest = if n == 1 { format!("{WALLPAPER_DIR}/{stem}.{ext}") } else { format!("{WALLPAPER_DIR}/{stem} {n}.{ext}") };
        if !vibe_proto::wallpaper_ok(&dest) {
            return Err(String::from("Its name cannot be used."));
        }
        match fs::read(&dest) {
            Ok(existing) if existing == data => return Ok(dest),
            Ok(_) => continue,
            Err(_) => {}
        }
        let tmp = format!("{WALLPAPER_DIR}/.adding.{ext}");
        fs::write(&tmp, &data).map_err(|e| format!("It cannot be copied ({}).", vibe_app::dialogs::describe(e)))?;
        if let Err(e) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("It cannot be copied ({}).", vibe_app::dialogs::describe(e)));
        }
        return Ok(dest);
    }
    Err(String::from("Too many pictures share its name."))
}
