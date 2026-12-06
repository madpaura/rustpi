//! The Bluetooth page (the Raspberry Pi's radio, booted with `bt=on`): the controller's state,
//! paired devices (forget one), nearby devices (scan, pair one) and the pairing's progress,
//! with the passkey to type when the device is a keyboard.
//!
//! * Every kernel call here returns at once (a scan runs 30 s in the kernel, a pairing reports
//!   its phases through the status), so no worker thread is needed.
//! * The kernel has no change notification for Bluetooth: the page reads the status while it
//!   is shown and the window is not minimized, twice a second during a scan or a pairing
//!   (the passkey must show at once), every 2 s otherwise (devices connecting by themselves).
//!   Hidden, it takes no wake-ups.
//! * Scanning, pairing and forgetting need the resource the launcher gives Settings
//!   (`network`: `NET_ADMIN`); without it the buttons are disabled and say why.
//! * Lines `settings: bt ...` on the console follow what happens, for automated checks.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::dialogs::{Dialogs, MessageBox};
use vibe_app::{Context, SourceId};
use vibe_rt::abi::{BtAddr, BtDevice, BtStatus, bt as b};
use vibe_rt::{Handle, bt, println};
use vibe_ui::*;

use crate::Msg;

/// Rows for paired devices (the kernel keeps at most this many).
const PAIRED_ROWS: usize = b::MAX_PAIRED;
/// Rows for nearby devices (the strongest named ones).
const NEARBY_ROWS: usize = 10;

const FAST_MS: u64 = 500;
const SLOW_MS: u64 = 2000;

#[derive(Clone)]
pub enum BtMsg {
    Tick,
    Scan,
    StopScan,
    /// Pair with nearby row `k`.
    Pair(usize),
    /// Forget paired row `k` (asks first).
    Forget(usize),
    ForgetAnswer(Option<usize>),
    /// Hides the pairing panel.
    Dismiss,
}

fn m(x: BtMsg) -> Msg {
    Msg::Bt(x)
}

#[derive(Default)]
pub struct BtIds {
    status: WidgetId,
    detail: WidgetId,
    scan: WidgetId,
    stop: WidgetId,
    off_card: WidgetId,
    on_box: WidgetId,
    // Pairing progress.
    pair_card: WidgetId,
    pair_title: WidgetId,
    pair_text: WidgetId,
    passkey_box: WidgetId,
    passkey: WidgetId,
    pair_error: WidgetId,
    dismiss: WidgetId,
    // Paired devices.
    paired_rows: [WidgetId; PAIRED_ROWS],
    paired_names: [WidgetId; PAIRED_ROWS],
    paired_infos: [WidgetId; PAIRED_ROWS],
    forgets: [WidgetId; PAIRED_ROWS],
    paired_empty: WidgetId,
    // Nearby devices.
    nearby_rows: [WidgetId; NEARBY_ROWS],
    nearby_names: [WidgetId; NEARBY_ROWS],
    nearby_infos: [WidgetId; NEARBY_ROWS],
    pairs: [WidgetId; NEARBY_ROWS],
    nearby_empty: WidgetId,
    note: WidgetId,
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut BtIds) -> WidgetId {
    crate::pages::page(
        b,
        "Bluetooth",
        "Bluetooth LE keyboards and mice. Paired devices reconnect by themselves: press a key \
         or move the mouse.",
        |b| {
            b.card().spacing(10).children(|b| {
                b.row()
                    .spacing(12)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.icon(Icon::Bluetooth, 28).tone(Tone::Accent);
                        b.column().spacing(2).fill().children(|b| {
                            b.heading("Bluetooth").bind(&mut ids.status);
                            b.caption("").wrap().bind(&mut ids.detail);
                        });
                        b.button("Stop")
                            .visible(false)
                            .on_click(m(BtMsg::StopScan))
                            .bind(&mut ids.stop);
                        b.button("Scan")
                            .primary()
                            .on_click(m(BtMsg::Scan))
                            .bind(&mut ids.scan);
                    });
            });
            ids.off_card = b.card().spacing(8).visible(false).children(|b| {
                b.label("Bluetooth is off");
                b.caption(
                    "It starts when the machine boots with bt=on in its boot options \
                         (cmdline.txt on the card). It then takes over the Pi's serial pins: the \
                         kernel log stays readable with dmesg.",
                )
                .wrap();
            });
            ids.on_box = b.column().spacing(16).children(|b| {
                ids.pair_card = b.card().spacing(8).visible(false).children(|b| {
                    b.row()
                        .spacing(12)
                        .align_items(Align::Center)
                        .children(|b| {
                            b.label("").fill().bind(&mut ids.pair_title);
                            b.button("Close")
                                .visible(false)
                                .on_click(m(BtMsg::Dismiss))
                                .bind(&mut ids.dismiss);
                        });
                    b.caption("").wrap().bind(&mut ids.pair_text);
                    ids.passkey_box = b.column().spacing(4).visible(false).children(|b| {
                        b.label("On the keyboard, type this number, then press Enter:");
                        b.title("").bind(&mut ids.passkey);
                    });
                    b.label("")
                        .small()
                        .tone(Tone::Danger)
                        .wrap()
                        .visible(false)
                        .bind(&mut ids.pair_error);
                });
                b.card().spacing(0).children(|b| {
                    b.heading("My devices");
                    b.separator();
                    for k in 0..PAIRED_ROWS {
                        ids.paired_rows[k] = b
                            .row()
                            .spacing(16)
                            .min_height(42)
                            .align_items(Align::Center)
                            .visible(false)
                            .children(|b| {
                                b.label("").fill().bind(&mut ids.paired_names[k]);
                                b.label("").dim().small().bind(&mut ids.paired_infos[k]);
                                b.button("Forget")
                                    .on_click(m(BtMsg::Forget(k)))
                                    .bind(&mut ids.forgets[k]);
                            });
                    }
                    b.label("No devices paired yet.")
                        .dim()
                        .small()
                        .wrap()
                        .bind(&mut ids.paired_empty);
                });
                b.card().spacing(0).children(|b| {
                    b.heading("Nearby devices");
                    b.separator();
                    for k in 0..NEARBY_ROWS {
                        ids.nearby_rows[k] = b
                            .row()
                            .spacing(16)
                            .min_height(42)
                            .align_items(Align::Center)
                            .visible(false)
                            .children(|b| {
                                b.label("").fill().bind(&mut ids.nearby_names[k]);
                                b.label("").dim().small().bind(&mut ids.nearby_infos[k]);
                                b.button("Pair")
                                    .on_click(m(BtMsg::Pair(k)))
                                    .bind(&mut ids.pairs[k]);
                            });
                    }
                    b.label("").dim().small().wrap().bind(&mut ids.nearby_empty);
                });
                b.caption("").wrap().bind(&mut ids.note);
            });
        },
    )
}

fn name_of(d: &BtDevice) -> String {
    let n = &d.name[..(d.name_len as usize).min(d.name.len())];
    String::from_utf8_lossy(n)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn signal_text(rssi: i8) -> &'static str {
    match rssi {
        0 => "",
        r if r >= -60 => "strong signal",
        r if r >= -75 => "good signal",
        _ => "weak signal",
    }
}

/// "Keyboard", "Mouse", "" with an upper-case first letter.
fn kind_text(k: u8) -> String {
    let s = bt::kind_name(k);
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Joins the non-empty parts with " · ".
fn dots(parts: &[&str]) -> String {
    let mut s = String::new();
    for p in parts.iter().filter(|p| !p.is_empty()) {
        if !s.is_empty() {
            s.push_str(" \u{b7} ");
        }
        s.push_str(p);
    }
    s
}

pub struct BtPage {
    ids: BtIds,
    cx: Context<Msg>,
    resource: Option<Handle>,
    status: BtStatus,
    paired: Vec<BtDevice>,
    nearby: Vec<BtDevice>,
    /// Devices seen without a name (not listed).
    unnamed: usize,
    shown: bool,
    tick: Option<(SourceId, u64)>,
    /// The pairing this page started: the device and its name.
    pairing: Option<(BtAddr, String)>,
    /// The phase last shown for it.
    phase: u8,
    /// The device a Forget confirmation is about.
    forgetting: Option<(BtAddr, String)>,
    /// A scan was started from here (the list is then worth explaining when empty).
    scanned: bool,
    /// The last summary logged (one line per change).
    logged: String,
}

impl BtPage {
    pub fn new(ids: BtIds, cx: &Context<Msg>, resource: Option<Handle>) -> BtPage {
        BtPage {
            ids,
            cx: cx.clone(),
            resource,
            status: BtStatus::default(),
            paired: Vec::new(),
            nearby: Vec::new(),
            unnamed: 0,
            shown: false,
            tick: None,
            pairing: None,
            phase: b::PAIR_IDLE,
            forgetting: None,
            scanned: false,
            logged: String::new(),
        }
    }

    pub fn init(&mut self, ui: &mut Ui<Msg>) {
        self.refresh(ui);
    }

    fn present(&self) -> bool {
        self.status.state == b::STATE_READY
    }

    fn scanning(&self) -> bool {
        self.status.flags & b::STATUS_SCANNING != 0
    }

    fn pair_active(&self) -> bool {
        self.pairing.is_some()
            && matches!(
                self.phase,
                b::PAIR_CONNECTING | b::PAIR_PAIRING | b::PAIR_PASSKEY | b::PAIR_DISCOVERING
            )
    }

    /// The page became shown or hidden (or the window was minimized or restored).
    pub fn set_shown(&mut self, ui: &mut Ui<Msg>, shown: bool) {
        let was = self.shown;
        self.shown = shown;
        if shown && !was {
            self.refresh(ui);
            // The first visit: look around at once if nothing is paired yet.
            if self.present() && !self.scanned && self.paired.is_empty() && !self.scanning() {
                self.scan(ui, true);
            }
        }
        self.schedule();
    }

    /// One timer while shown: fast during a scan or a pairing, slow otherwise.
    fn schedule(&mut self) {
        let want = (self.shown && self.present()).then(|| {
            if self.scanning() || self.pair_active() {
                FAST_MS
            } else {
                SLOW_MS
            }
        });
        match (want, self.tick) {
            (Some(p), Some((_, q))) if p == q => {}
            (want, old) => {
                if let Some((id, _)) = old {
                    self.cx.cancel(id);
                }
                self.tick = want.map(|p| (self.cx.every_visible(p, m(BtMsg::Tick)), p));
            }
        }
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, dialogs: &mut Dialogs<Msg>, msg: BtMsg) {
        match msg {
            BtMsg::Tick => self.refresh(ui),
            BtMsg::Scan => self.scan(ui, true),
            BtMsg::StopScan => self.scan(ui, false),
            BtMsg::Pair(k) => {
                if let Some(d) = self.nearby.get(k).copied() {
                    self.pair(ui, d);
                }
            }
            BtMsg::Forget(k) => {
                let Some(d) = self.paired.get(k) else { return };
                let name = name_of(d);
                let shown = if name.is_empty() {
                    bt::addr_text(&d.addr)
                } else {
                    name
                };
                let text = format!(
                    "\u{201c}{shown}\u{201d} is disconnected and its pairing deleted. To use it \
                     again, put it in pairing mode and pair it here."
                );
                self.forgetting = Some((d.addr, shown));
                dialogs.message(
                    ui,
                    MessageBox::new("Forget this device?", &text)
                        .icon(Icon::Warning)
                        .destructive("Forget")
                        .cancel("Cancel"),
                    |a| m(BtMsg::ForgetAnswer(a)),
                );
            }
            BtMsg::ForgetAnswer(a) => {
                if let Some((addr, name)) = self.forgetting.take()
                    && a == Some(0)
                {
                    self.forget(ui, addr, &name);
                }
            }
            BtMsg::Dismiss => {
                if !self.pair_active() {
                    self.pairing = None;
                    ui.set_visible(self.ids.pair_card, false);
                }
            }
        }
    }

    fn scan(&mut self, ui: &mut Ui<Msg>, on: bool) {
        let Some(res) = &self.resource else { return };
        match bt::scan(res, on) {
            Ok(()) => {
                println!(
                    "settings: bt scan {}",
                    if on { "started" } else { "stopped" }
                );
                if on {
                    self.scanned = true;
                }
            }
            Err(e) => {
                println!("settings: bt scan failed: {:?}", e);
                self.show_pair_panel(ui, "Scan failed", "", Some(bt::error_text(e)));
            }
        }
        self.refresh(ui);
    }

    fn pair(&mut self, ui: &mut Ui<Msg>, d: BtDevice) {
        let Some(res) = &self.resource else { return };
        if self.pair_active() {
            return;
        }
        // Connecting while scanning slows both down on this chip: the device is found.
        if self.scanning() {
            let _ = bt::scan(res, false);
        }
        let mut name = name_of(&d);
        if name.is_empty() {
            name = bt::addr_text(&d.addr);
        }
        match bt::pair(res, &d.addr) {
            Ok(()) => {
                println!("settings: bt pair {} requested", bt::addr_text(&d.addr));
                self.pairing = Some((d.addr, name));
                self.phase = b::PAIR_CONNECTING;
                self.show_phase(ui);
            }
            Err(e) => {
                println!("settings: bt pair failed: {:?}", e);
                self.show_pair_panel(
                    ui,
                    &format!("Could not pair with \u{201c}{name}\u{201d}"),
                    "",
                    Some(bt::error_text(e)),
                );
            }
        }
        self.refresh(ui);
    }

    fn forget(&mut self, ui: &mut Ui<Msg>, addr: BtAddr, name: &str) {
        let Some(res) = &self.resource else { return };
        match bt::forget(res, &addr) {
            Ok(()) => {
                println!("settings: bt forget {}", bt::addr_text(&addr));
                if self.pairing.as_ref().is_some_and(|(a, _)| *a == addr) && !self.pair_active() {
                    self.pairing = None;
                    ui.set_visible(self.ids.pair_card, false);
                }
            }
            Err(e) => {
                println!("settings: bt forget failed: {:?}", e);
                self.show_pair_panel(
                    ui,
                    &format!("Could not forget \u{201c}{name}\u{201d}"),
                    "",
                    Some(bt::error_text(e)),
                );
            }
        }
        self.refresh(ui);
    }

    fn show_pair_panel(&mut self, ui: &mut Ui<Msg>, title: &str, text: &str, err: Option<&str>) {
        let ids = &self.ids;
        ui.set_visible(ids.pair_card, true);
        ui.set_text(ids.pair_title, title);
        ui.set_text(ids.pair_text, text);
        ui.set_visible(ids.pair_text, !text.is_empty());
        ui.set_text(ids.pair_error, err.unwrap_or(""));
        ui.set_visible(ids.pair_error, err.is_some());
        ui.set_visible(ids.passkey_box, false);
        ui.set_visible(ids.dismiss, true);
    }

    /// The pairing panel for the phase reached.
    fn show_phase(&mut self, ui: &mut Ui<Msg>) {
        let Some((_, name)) = &self.pairing else {
            return;
        };
        let st = self.status;
        let (title, text, err): (String, &str, Option<&str>) = match self.phase {
            b::PAIR_CONNECTING => (
                format!("Connecting to \u{201c}{name}\u{201d}\u{2026}"),
                "Keep the device in pairing mode.",
                None,
            ),
            b::PAIR_PAIRING => (
                format!("Pairing with \u{201c}{name}\u{201d}\u{2026}"),
                "",
                None,
            ),
            b::PAIR_PASSKEY => (format!("Pairing with \u{201c}{name}\u{201d}"), "", None),
            b::PAIR_DISCOVERING => (
                format!("Paired with \u{201c}{name}\u{201d}"),
                "Setting it up\u{2026}",
                None,
            ),
            b::PAIR_DONE => (
                format!("\u{201c}{name}\u{201d} is ready"),
                "It works now and reconnects by itself after a restart.",
                None,
            ),
            b::PAIR_FAILED => (
                format!("Could not pair with \u{201c}{name}\u{201d}"),
                "",
                Some(bt::reason_text(st.reason)),
            ),
            _ => return,
        };
        let ids = &self.ids;
        ui.set_visible(ids.pair_card, true);
        ui.set_text(ids.pair_title, &title);
        ui.set_text(ids.pair_text, text);
        ui.set_visible(ids.pair_text, !text.is_empty());
        ui.set_text(ids.pair_error, err.unwrap_or(""));
        ui.set_visible(ids.pair_error, err.is_some());
        let passkey = self.phase == b::PAIR_PASSKEY;
        if passkey {
            let p = st.passkey % 1_000_000;
            ui.set_text(ids.passkey, &format!("{:03} {:03}", p / 1000, p % 1000));
        }
        ui.set_visible(ids.passkey_box, passkey);
        ui.set_visible(
            ids.dismiss,
            matches!(self.phase, b::PAIR_DONE | b::PAIR_FAILED),
        );
    }

    /// Re-reads the controller and the devices and shows them.
    pub fn refresh(&mut self, ui: &mut Ui<Msg>) {
        self.status = bt::status().unwrap_or_default();
        let present = self.present();
        ui.set_visible(self.ids.off_card, !present);
        ui.set_visible(self.ids.on_box, present);
        if !present {
            ui.set_text(self.ids.status, "Bluetooth is off");
            ui.set_text(self.ids.detail, "No Bluetooth on this machine right now.");
            ui.set_visible(self.ids.scan, false);
            ui.set_visible(self.ids.stop, false);
            self.log("off");
            self.schedule();
            return;
        }
        let devices = bt::devices().unwrap_or_default();
        self.paired.clear();
        self.nearby.clear();
        self.unnamed = 0;
        for d in devices {
            if d.flags & b::DEVICE_PAIRED != 0 {
                self.paired.push(d);
            } else if d.name_len == 0 {
                self.unnamed += 1;
            } else {
                self.nearby.push(d);
            }
        }
        // Strongest first (0 means unknown: last).
        self.nearby.sort_by_key(|d| {
            if d.rssi == 0 {
                i16::MAX
            } else {
                -(d.rssi as i16)
            }
        });

        // The pairing this page started.
        if let Some((addr, _)) = &self.pairing
            && self.status.pair_addr.addr == addr.addr
            && self.status.pair_phase != self.phase
            && self.status.pair_phase != b::PAIR_IDLE
        {
            self.phase = self.status.pair_phase;
            println!(
                "settings: bt pair phase {}",
                [
                    "idle",
                    "connecting",
                    "pairing",
                    "passkey",
                    "discovering",
                    "done",
                    "failed"
                ]
                .get(self.phase as usize)
                .unwrap_or(&"?")
            );
            self.show_phase(ui);
        }

        let st = self.status;
        let scanning = self.scanning();
        ui.set_text(self.ids.status, "Bluetooth is on");
        let connected = match st.connected {
            0 => String::from("no device connected"),
            1 => String::from("1 device connected"),
            n => format!("{n} devices connected"),
        };
        let detail = dots(&[
            &format!("Address {}", bt::addr_text(&st.addr)),
            &connected,
            if scanning {
                "looking for devices\u{2026}"
            } else {
                ""
            },
        ]);
        ui.set_text(self.ids.detail, &detail);
        ui.set_visible(self.ids.scan, !scanning);
        ui.set_visible(self.ids.stop, scanning);

        for k in 0..PAIRED_ROWS {
            let d = self.paired.get(k);
            ui.set_visible(self.ids.paired_rows[k], d.is_some());
            let Some(d) = d else { continue };
            let name = name_of(d);
            ui.set_text(
                self.ids.paired_names[k],
                if name.is_empty() {
                    "Unnamed device"
                } else {
                    &name
                },
            );
            let state = if d.flags & b::DEVICE_INPUT != 0 {
                "In use"
            } else if d.flags & b::DEVICE_CONNECTED != 0 {
                "Connected"
            } else {
                "Not connected"
            };
            ui.set_text(
                self.ids.paired_infos[k],
                &dots(&[&kind_text(d.kind), state]),
            );
        }
        ui.set_visible(self.ids.paired_empty, self.paired.is_empty());

        for k in 0..NEARBY_ROWS {
            let d = self.nearby.get(k);
            ui.set_visible(self.ids.nearby_rows[k], d.is_some());
            let Some(d) = d else { continue };
            ui.set_text(self.ids.nearby_names[k], &name_of(d));
            ui.set_text(
                self.ids.nearby_infos[k],
                &dots(&[&kind_text(d.kind), signal_text(d.rssi)]),
            );
        }
        let mut empty = String::new();
        if self.nearby.is_empty() {
            empty.push_str(if scanning {
                "Looking\u{2026} Put the keyboard or mouse in pairing mode (usually: hold its \
                 Bluetooth or connect button until a light blinks)."
            } else if self.scanned {
                "Nothing found. Put the device in pairing mode, then press Scan."
            } else {
                "Press Scan to look for devices in pairing mode."
            });
        } else if self.nearby.len() > NEARBY_ROWS {
            empty.push_str("Weaker devices are not listed.");
        }
        if self.unnamed > 0 {
            if !empty.is_empty() {
                empty.push(' ');
            }
            empty.push_str(&match self.unnamed {
                1 => String::from("1 device without a name is not listed."),
                n => format!("{n} devices without a name are not listed."),
            });
        }
        ui.set_text(self.ids.nearby_empty, &empty);
        ui.set_visible(self.ids.nearby_empty, !empty.is_empty());

        ui.set_text(
            self.ids.note,
            if self.resource.is_none() {
                "Pairing needs permission: open Settings from the launcher."
            } else {
                "Keyboards and mice that use Bluetooth LE (most recent ones) are supported. \
                 Classic-only devices, phones and audio are not yet."
            },
        );

        // Buttons enabled only when they can act.
        let may = self.resource.is_some();
        let busy = self.pair_active();
        ui.set_enabled(self.ids.scan, may && !busy);
        ui.set_enabled(self.ids.stop, may);
        for &id in self.ids.forgets.iter().chain(&self.ids.pairs) {
            ui.set_enabled(id, may && !busy);
        }

        let summary = format!(
            "on, {} paired, {} nearby, {} connected{}",
            self.paired.len(),
            self.nearby.len(),
            st.connected,
            if scanning { ", scanning" } else { "" }
        );
        self.log(&summary);
        self.schedule();
    }

    fn log(&mut self, s: &str) {
        if self.logged != s {
            println!("settings: bt {s}");
            self.logged = String::from(s);
        }
    }
}
