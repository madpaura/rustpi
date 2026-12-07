//! The Benchmark window: choose the groups, start `/bin/bench --progress` in a session, follow
//! its records live (a tile per group with its progress, an overall bar, a results table with
//! the last run's values and the change), stop it with Ctrl-C (it removes its disk files),
//! and keep the results in `/data/bench/results.tsv` for the next comparison.
//!
//! The window waits on `bench`'s output channel and its process: no polling. A once-a-second
//! timer only refreshes the elapsed time, and only while a run is going.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use benchmark::history::History;
use benchmark::proto::{LineBuf, parse};
use benchmark::run::{Change, Run, State};
use benchmark::table::{ResultRow, Results};
use benchmark::{GROUPS, title};
use vibe_app::{Context, SourceId, WindowOptions};
use vibe_rt::abi::signals;
use vibe_rt::process::Command;
use vibe_rt::session::Session;
use vibe_rt::time::Instant;
use vibe_rt::tty::WinSize;
use vibe_rt::{fs, println};
use vibe_ui::*;

vibe_rt::entry!(main);

const RESULTS_DIR: &str = "/data/bench";
const RESULTS_FILE: &str = "/data/bench/results.tsv";
/// After asking `bench` to stop because the window is closing, how long to wait for it.
const CLOSE_GRACE_MS: u64 = 5000;

const ICONS: [Icon; 7] = [
    Icon::Cpu,
    Icon::Memory,
    Icon::Settings,
    Icon::Folder,
    Icon::Network,
    Icon::Lock,
    Icon::Image,
];
/// Groups ticked at start (graphics is long and has its own app-free numbers).
const DEFAULT_ON: [bool; 7] = [true, true, true, true, true, true, false];

#[derive(Clone, Debug)]
enum Msg {
    StartStop,
    Output,
    Exited,
    Tick,
    Close,
    CloseTimeout,
    Select(usize),
    /// A group was ticked or unticked.
    Toggled,
}

struct Tile {
    status: WidgetId,
    bar: WidgetId,
}

struct Bench {
    cx: Context<Msg>,
    // Controls.
    checks: [WidgetId; 7],
    quick: WidgetId,
    peer: WidgetId,
    start: WidgetId,
    // Progress.
    headline: WidgetId,
    detail: WidgetId,
    overall: WidgetId,
    tiles: [Tile; 7],
    // Results.
    table: WidgetId,
    note: WidgetId,
    machine: WidgetId,
    saved: WidgetId,
    // The run.
    session: Option<Session>,
    out_watch: Option<SourceId>,
    tick: Option<SourceId>,
    lines: LineBuf,
    run: Run,
    started: Instant,
    stopping: bool,
    closing: bool,
    history: History,
    /// Results of this run, merged into `history` when it ends.
    fresh: History,
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Benchmark", 980, 700)
            .min_size(720, 520)
            .app("Benchmark", Icon::Clock),
        Bench::new,
    )
}

impl Bench {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Bench {
        let history = fs::read_to_string(RESULTS_FILE)
            .map(|t| History::parse(&t))
            .unwrap_or_default();
        let mut b = Bench {
            cx: cx.clone(),
            checks: [WidgetId::NONE; 7],
            quick: WidgetId::NONE,
            peer: WidgetId::NONE,
            start: WidgetId::NONE,
            headline: WidgetId::NONE,
            detail: WidgetId::NONE,
            overall: WidgetId::NONE,
            tiles: core::array::from_fn(|_| Tile {
                status: WidgetId::NONE,
                bar: WidgetId::NONE,
            }),
            table: WidgetId::NONE,
            note: WidgetId::NONE,
            machine: WidgetId::NONE,
            saved: WidgetId::NONE,
            session: None,
            out_watch: None,
            tick: None,
            lines: LineBuf::default(),
            run: Run::default(),
            started: Instant::now(),
            stopping: false,
            closing: false,
            history,
            fresh: History::default(),
        };
        let remembered = b.history.entries.len();
        ui.build(|u| {
            u.column().fill().children(|u| {
                u.row()
                    .insets(Insets::xy(16, 10))
                    .spacing(14)
                    .style(PanelStyle::Toolbar)
                    .children(|u| {
                        for (k, (_, t)) in GROUPS.iter().enumerate() {
                            u.checkbox(t, DEFAULT_ON[k])
                                .on_toggle(|_| Msg::Toggled)
                                .bind(&mut b.checks[k]);
                        }
                        u.spacer();
                        u.switch(false)
                            .text("Quick")
                            .tooltip("Short measurements: quicker, only indicative")
                            .bind(&mut b.quick);
                        u.text_field("")
                            .placeholder("Peer HOST:5201")
                            .tooltip(
                                "A computer running `cargo xtask bench-peer`: Network also \
                                 measures the real link to it",
                            )
                            .width(150)
                            .bind(&mut b.peer);
                        u.button("Start")
                            .icon(Icon::Play)
                            .primary()
                            .default_button()
                            .on_click(Msg::StartStop)
                            .bind(&mut b.start);
                    });
                u.column().fill().padding(16).spacing(12).children(|u| {
                    u.card().spacing(8).children(|u| {
                        u.row().spacing(12).children(|u| {
                            u.heading("Ready").fill().bind(&mut b.headline);
                            u.label("").dim().bind(&mut b.detail);
                        });
                        u.progress(0.0).bind(&mut b.overall);
                    });
                    u.row()
                        .spacing(10)
                        .align_items(Align::Stretch)
                        .children(|u| {
                            for (k, (_, t)) in GROUPS.iter().enumerate() {
                                u.card()
                                    .flex(1)
                                    .spacing(6)
                                    .insets(Insets::xy(12, 10))
                                    .children(|u| {
                                        u.row().spacing(6).children(|u| {
                                            u.icon(ICONS[k], 16).tone(Tone::Accent);
                                            u.label(t).fill();
                                        });
                                        u.caption("Not selected").bind(&mut b.tiles[k].status);
                                        u.progress(0.0).bind(&mut b.tiles[k].bar);
                                    });
                            }
                        });
                    u.card()
                        .fill()
                        .spacing(6)
                        .insets(Insets::xy(0, 6))
                        .children(|u| {
                            u.list(Results::default())
                                .columns(Results::columns())
                                .header(true)
                                .fill()
                                .on_select(Msg::Select)
                                .bind(&mut b.table);
                        });
                    u.caption("").wrap().bind(&mut b.note);
                });
                u.row()
                    .insets(Insets::new(16, 6, 16, 6))
                    .spacing(12)
                    .style(PanelStyle::StatusBar)
                    .children(|u| {
                        u.label("").small().dim().fill().bind(&mut b.machine);
                        u.label(&if remembered > 0 {
                            format!("Comparing with {remembered} saved results")
                        } else {
                            String::from("No saved results yet")
                        })
                        .small()
                        .dim()
                        .bind(&mut b.saved);
                    });
            });
        });
        ui.on_close_requested(Msg::Close);
        b.show_selection(ui);
        b
    }

    fn running(&self) -> bool {
        self.session.is_some()
    }

    /// The tiles of groups that are not ticked say so (before a run).
    fn show_selection(&self, ui: &mut Ui<Msg>) {
        for k in 0..GROUPS.len() {
            let on = ui.checked(self.checks[k]);
            ui.set_text(
                self.tiles[k].status,
                if on { "Waiting" } else { "Not selected" },
            );
            ui.set_value(self.tiles[k].bar, 0.0);
        }
    }

    fn start(&mut self, ui: &mut Ui<Msg>) {
        let keys: Vec<&str> = GROUPS
            .iter()
            .enumerate()
            .filter(|(k, _)| ui.checked(self.checks[*k]))
            .map(|(_, (g, _))| *g)
            .collect();
        if keys.is_empty() {
            ui.set_text(self.note, "Tick at least one group to measure.");
            return;
        }
        let peer = String::from(ui.text(self.peer).trim());
        let mut args: Vec<&str> = Vec::from(["--progress"]);
        args.extend(keys.iter().copied());
        if ui.checked(self.quick) {
            args.push("--quick");
        }
        if !peer.is_empty() {
            args.push("--peer");
            args.push(&peer);
        }
        // A size gives the program a control channel: Stop is its Ctrl-C.
        let size = WinSize {
            cols: 120,
            rows: 40,
            width_px: 0,
            height_px: 0,
        };
        let s = match Session::spawn(
            Command::new("/bin/bench").args(args.iter().copied()),
            Some(size),
        ) {
            Ok(s) => s,
            Err(e) => {
                ui.set_text(self.note, &format!("Could not start /bin/bench: {e:?}"));
                return;
            }
        };
        let out = self
            .cx
            .watch(s.output(), signals::READABLE | signals::PEER_CLOSED, |_| {
                Msg::Output
            })
            .ok();
        let _ = self
            .cx
            .watch_once(s.process(), signals::TERMINATED, |_| Msg::Exited);
        self.session = Some(s);
        self.out_watch = out;
        self.tick = Some(self.cx.every(1000, Msg::Tick));
        self.lines = LineBuf::default();
        self.run = Run::new(&keys);
        self.fresh = History::default();
        self.started = Instant::now();
        self.stopping = false;
        if let Some(t) = ui.list_model_mut::<Results>(self.table) {
            t.rows.clear();
        }
        self.show_selection(ui);
        for c in self.checks {
            ui.set_enabled(c, false);
        }
        ui.set_enabled(self.quick, false);
        ui.set_enabled(self.peer, false);
        ui.set_text(self.start, "Stop");
        ui.set_text(self.note, "");
        ui.set_text(self.headline, "Starting…");
        ui.set_value(self.overall, 0.0);
        println!("benchmark: started bench {}", args.join(" "));
    }

    fn stop(&mut self, ui: &mut Ui<Msg>) {
        if let Some(s) = &mut self.session {
            s.interrupt();
            self.stopping = true;
            ui.set_text(self.headline, "Stopping…");
            ui.set_enabled(self.start, false);
        }
    }

    /// Reads what `bench` printed and shows it.
    fn read(&mut self, ui: &mut Ui<Msg>) {
        let Some(s) = &mut self.session else { return };
        let mut bytes = Vec::new();
        s.read_output(256 << 10, |b| bytes.extend_from_slice(b));
        let closed = s.output_closed();
        let mut lines: Vec<String> = Vec::new();
        self.lines.push(&bytes, |l| lines.push(String::from(l)));
        if closed {
            self.lines.finish(|l| lines.push(String::from(l)));
            if let Some(w) = self.out_watch.take() {
                self.cx.cancel(w);
            }
        }
        for l in &lines {
            if let Some(rec) = parse(l) {
                let c = self.run.apply(rec);
                self.show(ui, c);
            }
        }
    }

    fn tile_index(&self, key: &str) -> Option<usize> {
        GROUPS.iter().position(|(k, _)| *k == key)
    }

    fn show_group(&self, ui: &mut Ui<Msg>, i: usize) {
        let g = &self.run.groups[i];
        if let Some(k) = self.tile_index(&g.key) {
            ui.set_text(self.tiles[k].status, &g.status());
            ui.set_value(self.tiles[k].bar, g.progress());
        }
    }

    fn show(&mut self, ui: &mut Ui<Msg>, c: Change) {
        match c {
            Change::Nothing => {}
            Change::Header => ui.set_text(self.machine, &self.run.header),
            Change::Plan => {
                for i in 0..self.run.groups.len() {
                    self.show_group(ui, i);
                }
            }
            Change::Group(i) => {
                self.show_group(ui, i);
                if let State::Failed(e) = &self.run.groups[i].state {
                    let t = format!("{} failed: {e}", title(&self.run.groups[i].key));
                    ui.set_text(self.note, &t);
                }
            }
            Change::Result(i, m) => {
                self.show_group(ui, i);
                let prev = self.history.get(&m.group, &m.name, &m.unit);
                self.fresh.set(&m.group, &m.name, m.value, &m.unit);
                let row = ResultRow::new(&m.group, &m.name, m.value, &m.unit, prev);
                if let Some(t) = ui.list_model_mut::<Results>(self.table) {
                    t.rows.push(row);
                }
            }
            Change::Done => {
                for i in 0..self.run.groups.len() {
                    self.show_group(ui, i);
                }
            }
        }
        self.show_progress(ui);
    }

    fn show_progress(&self, ui: &mut Ui<Msg>) {
        ui.set_value(self.overall, self.run.progress());
        if self.stopping || !self.running() {
            return;
        }
        let secs = self.started.elapsed().as_secs();
        let head = match self.run.current() {
            Some(g) => format!("Measuring {}", title(&g.key)),
            None => String::from("Starting…"),
        };
        ui.set_text(self.headline, &head);
        ui.set_text(
            self.detail,
            &format!(
                "{} results · {}:{:02}",
                self.run.results,
                secs / 60,
                secs % 60
            ),
        );
    }

    /// `bench` exited: final state, save, controls back.
    fn finished(&mut self, ui: &mut Ui<Msg>) {
        self.read(ui);
        let code = self
            .session
            .as_ref()
            .and_then(|s| s.try_status())
            .unwrap_or(-1);
        self.session = None;
        if let Some(w) = self.out_watch.take() {
            self.cx.cancel(w);
        }
        if let Some(t) = self.tick.take() {
            self.cx.cancel(t);
        }
        self.run.finish();
        for i in 0..self.run.groups.len() {
            self.show_group(ui, i);
        }
        let secs = self.started.elapsed().as_secs_f64();
        let stopped = self.run.done.is_some_and(|d| d.2) || self.stopping;
        let failed: Vec<String> = self
            .run
            .failures()
            .map(|(g, e)| format!("{}: {e}", title(g)))
            .collect();
        // Groups that ended without a result say why in their notes.
        let skipped: Vec<String> = self
            .run
            .groups
            .iter()
            .filter(|g| g.state == State::Done && g.got == 0)
            .map(|g| format!("{}: {}", title(&g.key), g.notes.join(" · ")))
            .collect();
        ui.set_text(
            self.headline,
            if stopped {
                "Stopped"
            } else if !failed.is_empty() || code != 0 {
                "Finished with errors"
            } else {
                "Finished"
            },
        );
        ui.set_text(
            self.detail,
            &format!("{} results in {secs:.0} s", self.run.results),
        );
        if !failed.is_empty() || !skipped.is_empty() {
            let mut all = failed.clone();
            all.extend(skipped);
            ui.set_text(self.note, &all.join(" · "));
        } else if code != 0 && !stopped {
            ui.set_text(self.note, &format!("bench ended with status {code}"));
        }
        if self.run.done.is_none() && !stopped {
            ui.set_value(self.overall, self.run.progress());
        } else if !stopped {
            ui.set_value(self.overall, 1.0);
        }
        self.save(ui);
        for c in self.checks {
            ui.set_enabled(c, true);
        }
        ui.set_enabled(self.quick, true);
        ui.set_enabled(self.peer, true);
        ui.set_enabled(self.start, true);
        ui.set_text(self.start, "Start");
        self.stopping = false;
        println!(
            "benchmark: bench ended ({code}), {} results",
            self.run.results
        );
        if self.closing {
            self.cx.quit(0);
        }
    }

    /// Merges this run's results into the saved ones (a stopped run keeps what it measured).
    fn save(&mut self, ui: &mut Ui<Msg>) {
        if self.fresh.entries.is_empty() {
            return;
        }
        for e in &self.fresh.entries {
            self.history.set(&e.group, &e.name, e.value, &e.unit);
        }
        let res = fs::create_dir_all(RESULTS_DIR)
            .and_then(|_| fs::write_atomic(RESULTS_FILE, self.history.to_text()));
        ui.set_text(
            self.saved,
            &match res {
                Ok(()) => format!("Saved to {RESULTS_FILE}: the next run compares with it"),
                Err(e) => format!("Could not save the results: {e:?}"),
            },
        );
    }
}

impl App for Bench {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::StartStop => {
                if self.running() {
                    self.stop(ui);
                } else {
                    self.start(ui);
                }
            }
            Msg::Output => self.read(ui),
            Msg::Exited => self.finished(ui),
            Msg::Tick => self.show_progress(ui),
            Msg::Close => {
                if self.running() {
                    // Let bench stop between measurements and remove its files first.
                    self.closing = true;
                    self.stop(ui);
                    self.cx.every(CLOSE_GRACE_MS, Msg::CloseTimeout);
                } else {
                    self.cx.quit(0);
                }
            }
            Msg::CloseTimeout => {
                if let Some(s) = &self.session {
                    s.kill();
                }
                self.cx.quit(0);
            }
            Msg::Toggled => {
                if !self.running() {
                    self.show_selection(ui);
                }
            }
            Msg::Select(i) => {
                let text = ui
                    .list_model::<Results>(self.table)
                    .and_then(|t| t.rows.get(i))
                    .map(|r| {
                        let group = r.group.clone();
                        let notes: Vec<String> = self
                            .run
                            .groups
                            .iter()
                            .find(|g| g.key == group)
                            .map(|g| g.notes.clone())
                            .unwrap_or_default();
                        if notes.is_empty() {
                            String::new()
                        } else {
                            format!("{}: {}", title(&group), notes.join(" · "))
                        }
                    })
                    .unwrap_or_default();
                ui.set_text(self.note, &text);
            }
        }
    }
}
