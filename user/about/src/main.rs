//! about: the About window — on a Raspberry Pi or a Banana Pi "About RustPi" (the RustPi logo
//! with the board's fruit, `vibe_brand::Identity`), elsewhere "About vibeOS". Live system figures (uptime, memory, processes; a periodic source
//! of the event loop) and the machine as the kernel describes it (`SYS_INFO` `HARDWARE`: board,
//! processor, memory, SoC sensors, firmware, display, storage, network, WiFi, USB, input; the
//! sensors refreshed every few seconds), the kernel command line; copy it all or close.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::{Context, WindowOptions};
use vibe_rt::sysinfo;
use vibe_ui::*;

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Second,
    Copy,
    Close,
    Logo(CanvasEvent),
}

/// Report sections in display order: key prefix and title.
const SECTIONS: [(&str, &str); 12] = [
    ("board", "Board"),
    ("cpu", "Processor"),
    ("memory", "Memory"),
    ("soc", "System on chip"),
    ("firmware", "Firmware"),
    ("display", "Display"),
    ("storage", "Storage"),
    ("network", "Network"),
    ("wifi", "WiFi"),
    ("bluetooth", "Bluetooth"),
    ("usb", "USB devices"),
    ("input", "Input devices"),
];

/// Keys not worth a row (raw codes shown in a friendlier form elsewhere).
const HIDDEN: [&str; 1] = ["board.compatible"];

struct About {
    cx: Context<Msg>,
    uptime: WidgetId,
    memory: WidgetId,
    procs: WidgetId,
    status: WidgetId,
    logo: WidgetId,
    /// The board's identity (its fruit in the logo).
    identity: Option<vibe_brand::Identity>,
    cmdline: String,
    /// Rows showing sensor values: report key and its label.
    live: Vec<(String, WidgetId)>,
    seconds: u32,
}

fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

fn uptime_text(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    match (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60) {
        (0, 0, m, s) => format!("{m} min {s:02} s"),
        (0, h, m, s) => format!("{h} h {m:02} min {s:02} s"),
        (d, h, m, _) => format!("{d} d {h} h {m:02} min"),
    }
}

/// "122000 MiB" as GiB when large.
fn size_text(v: &str) -> String {
    let mut out = String::new();
    let mut words = v.split(' ').peekable();
    while let Some(w) = words.next() {
        if !out.is_empty() {
            out.push(' ');
        }
        if words.peek().is_some_and(|n| n.starts_with("MiB"))
            && let Ok(n) = w.parse::<u64>()
            && n >= 2048
        {
            out.push_str(&format!("{}.{} GiB", n / 1024, n % 1024 * 10 / 1024));
            let unit = words.next().unwrap_or("");
            out.push_str(&unit[3..]);
            continue;
        }
        out.push_str(w);
    }
    out
}

/// A row's label and value for report entry `key` (`section.name`) = `value`.
fn present(key: &str, value: &str) -> (String, String) {
    let name = key.split_once('.').map_or(key, |(_, n)| n);
    if key == "firmware.build_time" {
        return ("Built".into(), value.into());
    }
    // Numbered entries (`storage.0`, `usb.004`): the device names itself.
    if name.chars().all(|c| c.is_ascii_digit()) {
        if key.starts_with("usb.") {
            let n = name.trim_start_matches('0');
            return (format!("Device {n}"), value.into());
        }
        if let Some((dev, rest)) = value.split_once(": ") {
            // "keyboard: USB HID 25a7:fa10" -> "Keyboard".
            let mut label = String::from(dev);
            if key.starts_with("input.")
                && let Some(c) = label.get_mut(0..1)
            {
                c.make_ascii_uppercase();
            }
            return (label, size_text(rest));
        }
        return (String::new(), value.into());
    }
    let mut label: String = name.replace('_', " ");
    if let Some(c) = label.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    if let Some(dev) = name.strip_prefix("usb_") {
        return (format!("USB drive ({dev})"), size_text(value));
    }
    let label = match name {
        "pcb_revision" => "PCB revision".into(),
        "sd_card" => "SD card".into(),
        "arm" => "ARM".into(),
        "gpu" => "GPU".into(),
        "model" if key.starts_with("cpu.") => "Core type".into(),
        _ => label,
    };
    (label, size_text(value))
}

/// A "Label ........ value" row; returns the value label.
fn row(b: &mut Builder<'_, Msg>, name: &str, value: &str) -> WidgetId {
    let mut id = WidgetId::NONE;
    b.row().spacing(16).min_height(26).children(|b| {
        b.label(name).dim().width(150);
        b.label(value).fill().wrap().bind(&mut id);
    });
    id
}

impl About {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> About {
        let si = sysinfo::system().ok();
        let cmdline = sysinfo::cmdline().unwrap_or_default();
        let hw = sysinfo::hardware().unwrap_or_default();
        let identity = identity(&hw, &cmdline);
        let rustpi = identity.is_some();
        let cpus = si.map_or(1, |s| s.cpu_count);
        let mut a = About {
            cx: cx.clone(),
            uptime: WidgetId::NONE,
            memory: WidgetId::NONE,
            procs: WidgetId::NONE,
            status: WidgetId::NONE,
            logo: WidgetId::NONE,
            identity,
            cmdline,
            live: Vec::new(),
            seconds: 0,
        };
        let screen = cx.screen_size();
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.scroll().fill().padding(24).spacing(18).children(|b| {
                    b.row()
                        .spacing(16)
                        .align_items(Align::Center)
                        .children(|b| {
                            if rustpi {
                                b.canvas(Color::TRANSPARENT)
                                    .width(72)
                                    .height(72)
                                    .on_event(Msg::Logo)
                                    .bind(&mut a.logo);
                            } else {
                                b.icon(Icon::Info, 48).tone(Tone::Accent);
                            }
                            b.column().spacing(2).fill().children(|b| {
                                b.title(if rustpi { "RustPi" } else { "vibeOS" });
                                if let Some(id) = identity {
                                    b.caption(&format!("An OS for {}, written in Rust", id.board()));
                                }
                                b.caption(&format!(
                                    "RustPi {} \u{b7} vibeOS {} \u{b7} arm64",
                                    vibe_rt::version!(),
                                    vibe_rt::version::VIBEOS
                                ));
                            });
                        });
                    b.card().spacing(2).children(|b| {
                        b.heading("System");
                        a.memory = row(b, "Memory in use", "");
                        b.separator();
                        a.uptime = row(b, "Uptime", "");
                        b.separator();
                        a.procs = row(b, "Processes", "");
                        b.separator();
                        row(
                            b,
                            "Screen",
                            &format!("{} \u{d7} {} ({} CPUs)", screen.w, screen.h, cpus),
                        );
                    });
                    for (prefix, title) in SECTIONS {
                        let entries: Vec<&(String, String)> = hw
                            .iter()
                            .filter(|(k, _)| {
                                k.split_once('.').is_some_and(|(s, _)| s == prefix)
                                    && !HIDDEN.contains(&k.as_str())
                            })
                            .collect();
                        if entries.is_empty() {
                            continue;
                        }
                        b.card().spacing(2).children(|b| {
                            b.heading(title);
                            for (i, (k, v)) in entries.iter().enumerate() {
                                if i > 0 {
                                    b.separator();
                                }
                                let (label, value) = present(k, v);
                                let id = row(b, &label, &value);
                                if k.starts_with("soc.") || k.starts_with("cpu.clock") {
                                    a.live.push((k.clone(), id));
                                }
                            }
                        });
                    }
                    b.card().spacing(4).children(|b| {
                        b.heading("Credits");
                        b.label(&format!(
                            "RustPi is a port of vibeOS {} (MIT licence) to the Raspberry Pi{}.",
                            vibe_rt::version::VIBEOS,
                            if identity == Some(vibe_brand::Identity::BananaPi) {
                                " and the Banana Pi"
                            } else {
                                ""
                            }
                        ));
                        b.label(vibe_rt::version::VIBEOS_URL).dim();
                    });
                    b.column().spacing(6).children(|b| {
                        b.label("Kernel command line").small().dim();
                        let shown = if a.cmdline.is_empty() {
                            "(empty)"
                        } else {
                            a.cmdline.as_str()
                        };
                        b.label(shown).mono().wrap().max_lines(3);
                    });
                });
                b.row()
                    .insets(Insets::new(24, 12, 24, 12))
                    .spacing(8)
                    .style(PanelStyle::StatusBar)
                    .children(|b| {
                        b.label("").dim().small().fill().bind(&mut a.status);
                        b.button("Copy info").icon(Icon::Copy).on_click(Msg::Copy);
                        b.button("Close")
                            .primary()
                            .default_button()
                            .cancel_button()
                            .on_click(Msg::Close);
                    });
            });
        });
        a.refresh(ui);
        cx.every(1000, Msg::Second);
        a
    }

    fn refresh(&mut self, ui: &mut Ui<Msg>) {
        let Ok(s) = sysinfo::system() else { return };
        let used = s.total_ram.saturating_sub(s.free_ram);
        ui.set_text(
            self.memory,
            &format!("{} MiB of {} MiB", mib(used), mib(s.total_ram)),
        );
        ui.set_text(self.uptime, &uptime_text(s.uptime_ns));
        ui.set_text(
            self.procs,
            &format!("{} processes, {} threads", s.process_count, s.thread_count),
        );
        // Sensors and clocks move: every 5 s.
        self.seconds += 1;
        if self.seconds.is_multiple_of(5)
            && !self.live.is_empty()
            && let Ok(hw) = sysinfo::hardware()
        {
            for (k, id) in &self.live {
                if let Some((_, v)) = hw.iter().find(|(hk, _)| hk == k) {
                    ui.set_text(*id, &present(k, v).1);
                }
            }
        }
    }

    fn draw_logo(&self, ui: &mut Ui<Msg>) {
        ui.draw_canvas(self.logo, |d| {
            let size = d.size();
            d.canvas.clear(Color::TRANSPARENT);
            let style = if d.theme.dark {
                vibe_brand::LogoStyle {
                    ink: vibe_brand::palette::BONE,
                    gap: d.theme.colors.bg,
                }
            } else {
                vibe_brand::LogoStyle {
                    ink: vibe_brand::palette::FORGE,
                    gap: d.theme.colors.bg,
                }
            };
            let s = size.w.min(size.h) as f32;
            vibe_brand::draw_logo_of(
                self.identity.unwrap_or(vibe_brand::Identity::RaspberryPi),
                &mut d.canvas,
                &mut vibe_gfx::Rasterizer::new(),
                0.0,
                0.0,
                s,
                style,
                None,
            );
        });
    }

    fn summary(&self) -> String {
        let s = sysinfo::system().ok();
        let mut t = format!(
            "RustPi {}, vibeOS {}, arm64\nMemory: {} MiB\nUptime: {}\nCommand line: {}\n",
            vibe_rt::version!(),
            vibe_rt::version::VIBEOS,
            s.map_or(0, |s| mib(s.total_ram)),
            s.map_or(String::new(), |s| uptime_text(s.uptime_ns)),
            self.cmdline
        );
        for (k, v) in sysinfo::hardware().unwrap_or_default() {
            t.push_str(&format!("{k}: {v}\n"));
        }
        t
    }
}

impl App for About {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            // Nothing to show while minimized: skip the work.
            Msg::Second if self.cx.visible() => self.refresh(ui),
            Msg::Second => {}
            Msg::Copy => {
                ui.request(Request::SetClipboard(self.summary()));
                ui.set_text(self.status, "Copied to the clipboard");
            }
            Msg::Close => ui.close(),
            Msg::Logo(CanvasEvent::Resized(_)) => self.draw_logo(ui),
            Msg::Logo(_) => {}
        }
    }
}

/// The board's identity: from its model in the hardware report, else the command line's
/// `wallpaper=` (as the compositor decides it).
fn identity(hw: &[(String, String)], cmdline: &str) -> Option<vibe_brand::Identity> {
    let model = hw.iter().find(|(k, _)| k == "board.model").map(|(_, v)| v.as_str());
    vibe_brand::Identity::detect(model, cmdline.split(' '))
}

fn main() -> i32 {
    let hw = sysinfo::hardware().unwrap_or_default();
    let rustpi = identity(&hw, &sysinfo::cmdline().unwrap_or_default()).is_some();
    let title = if rustpi {
        "About RustPi"
    } else {
        "About vibeOS"
    };
    vibe_app::run(
        // The Pi's 1080p screen fits nearly all of it; elsewhere (QEMU's 800 rows) it scrolls.
        WindowOptions::new(title, 560, if rustpi { 860 } else { 620 })
            .app("About", Icon::Info)
            .min_size(420, 440)
            .centered(),
        About::new,
    )
}
