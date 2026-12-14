//! The Network page's WiFi card (machines with a WiFi radio: the Raspberry Pi 3): the
//! connection's state, the networks in range, joining one (its password typed in a password
//! field) and disconnecting.
//!
//! * Scanning (seconds) and joining (up to 30 s) block in the kernel, so each runs in a worker
//!   thread that writes its result to a channel the event loop watches: the window stays
//!   responsive and nothing polls.
//! * Joining needs the resource the launcher gives Settings (`network`: `NET_ADMIN`); without
//!   it the buttons are disabled and say why.
//! * The password is moved into the worker, erased there once the kernel has it, and wiped from
//!   the field (text, undo history). The kernel saves the joined network in its own part of the
//!   secret store (no program can read it back) and joins it at every start; Forget deletes it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::Context;
use vibe_rt::abi::{WifiNetwork, signals, wifi as w};
use vibe_rt::channel::Channel;
use vibe_rt::thread::{self, JoinHandle};
use vibe_rt::{Error, Handle, println, wifi};
use vibe_ui::*;

use crate::Msg;
use crate::network::NetMsg;

/// Rows of the network list (the strongest networks; the rest are left out).
const ROWS: usize = 12;

#[derive(Clone)]
pub enum WifiMsg {
    Scan,
    /// Connect on row `k`.
    Pick(usize),
    Join,
    Cancel,
    Disconnect,
    Forget,
    /// Switches the radio on or off.
    Power,
    /// A worker finished.
    Done,
}

fn m(x: WifiMsg) -> Msg {
    Msg::Net(NetMsg::Wifi(x))
}

#[derive(Default)]
pub struct WifiIds {
    card: WidgetId,
    status: WidgetId,
    detail: WidgetId,
    scan: WidgetId,
    disconnect: WidgetId,
    forget: WidgetId,
    power: WidgetId,
    list: WidgetId,
    rows: [WidgetId; ROWS],
    names: [WidgetId; ROWS],
    infos: [WidgetId; ROWS],
    connects: [WidgetId; ROWS],
    empty: WidgetId,
    ask: WidgetId,
    ask_title: WidgetId,
    password: WidgetId,
    join: WidgetId,
    result: WidgetId,
    result_error: WidgetId,
    note: WidgetId,
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut WifiIds) {
    ids.card = b.card().spacing(10).visible(false).children(|b| {
        b.row()
            .spacing(12)
            .align_items(Align::Center)
            .children(|b| {
                b.column().spacing(2).fill().children(|b| {
                    b.heading("WiFi").bind(&mut ids.status);
                    b.caption("").wrap().bind(&mut ids.detail);
                });
                b.button("Forget")
                    .visible(false)
                    .on_click(m(WifiMsg::Forget))
                    .bind(&mut ids.forget);
                b.button("Disconnect")
                    .visible(false)
                    .on_click(m(WifiMsg::Disconnect))
                    .bind(&mut ids.disconnect);
                b.button("Scan")
                    .on_click(m(WifiMsg::Scan))
                    .bind(&mut ids.scan);
                b.button("Turn Off")
                    .on_click(m(WifiMsg::Power))
                    .bind(&mut ids.power);
            });
        ids.list = b.column().spacing(0).children(|b| {
            b.separator();
            for k in 0..ROWS {
                ids.rows[k] = b
                    .row()
                    .spacing(16)
                    .min_height(38)
                    .align_items(Align::Center)
                    .visible(false)
                    .children(|b| {
                        b.label("").fill().bind(&mut ids.names[k]);
                        b.label("").dim().small().bind(&mut ids.infos[k]);
                        b.button("Connect")
                            .on_click(m(WifiMsg::Pick(k)))
                            .bind(&mut ids.connects[k]);
                    });
            }
            b.label("").dim().small().wrap().bind(&mut ids.empty);
        });
        ids.ask = b.column().spacing(8).visible(false).children(|b| {
            b.separator();
            b.label("").bind(&mut ids.ask_title);
            b.row()
                .spacing(12)
                .align_items(Align::Center)
                .children(|b| {
                    b.text_field("")
                        .password()
                        .placeholder("Password")
                        .width(260)
                        .on_submit(m(WifiMsg::Join))
                        .bind(&mut ids.password);
                    b.button("Connect")
                        .primary()
                        .on_click(m(WifiMsg::Join))
                        .bind(&mut ids.join);
                    b.button("Cancel").on_click(m(WifiMsg::Cancel));
                    b.spacer();
                });
        });
        b.label("")
            .small()
            .wrap()
            .visible(false)
            .bind(&mut ids.result);
        b.label("")
            .small()
            .tone(Tone::Danger)
            .wrap()
            .visible(false)
            .bind(&mut ids.result_error);
        b.caption("").wrap().bind(&mut ids.note);
    });
}

/// What a worker is doing.
enum Job {
    Scan,
    Join(Vec<u8>),
    Leave,
    Forget,
}

pub struct WifiCard {
    pub ids: WifiIds,
    cx: Context<Msg>,
    resource: Option<Handle>,
    present: bool,
    nets: Vec<WifiNetwork>,
    /// The network whose password is being asked for.
    picked: Option<WifiNetwork>,
    busy: Option<(Job, Channel, JoinHandle<()>)>,
    scanned: bool,
}

fn ssid_of(n: &WifiNetwork) -> &[u8] {
    &n.ssid[..n.ssid_len as usize]
}

fn ssid_text(b: &[u8]) -> String {
    b.iter()
        .map(|&c| {
            if (0x20..0x7f).contains(&c) {
                c as char
            } else {
                '?'
            }
        })
        .collect()
}

fn signal_text(rssi: i32) -> &'static str {
    match rssi {
        r if r >= -55 => "Excellent",
        r if r >= -67 => "Good",
        r if r >= -78 => "Fair",
        _ => "Weak",
    }
}

fn security_text(s: u8) -> &'static str {
    match s {
        w::SECURITY_OPEN => "Open",
        w::SECURITY_WEP => "WEP (not supported)",
        w::SECURITY_WPA2 => "WPA2",
        w::SECURITY_WPA3 => "WPA3 (not supported)",
        _ => "Enterprise (not supported)",
    }
}

/// A scan result as bytes on the worker's channel: name length, name, channel, security,
/// signal (i32 LE), BSSID.
fn encode(n: &WifiNetwork, out: &mut Vec<u8>) {
    out.push(n.ssid_len);
    out.extend_from_slice(ssid_of(n));
    out.push(n.channel);
    out.push(n.security);
    out.extend_from_slice(&n.rssi.to_le_bytes());
    out.extend_from_slice(&n.bssid);
}

fn decode(mut b: &[u8]) -> Vec<WifiNetwork> {
    let mut v = Vec::new();
    while let Some(&l) = b.first() {
        let l = l as usize;
        if l > w::SSID_MAX || b.len() < 1 + l + 12 {
            break;
        }
        let mut n = WifiNetwork {
            ssid_len: l as u8,
            channel: b[1 + l],
            security: b[2 + l],
            rssi: i32::from_le_bytes([b[3 + l], b[4 + l], b[5 + l], b[6 + l]]),
            ..WifiNetwork::default()
        };
        n.ssid[..l].copy_from_slice(&b[1..1 + l]);
        n.bssid.copy_from_slice(&b[7 + l..13 + l]);
        v.push(n);
        b = &b[13 + l..];
    }
    v
}

fn erase(v: &mut Vec<u8>) {
    for b in v.iter_mut() {
        // SAFETY: a valid byte of `v`; volatile so the erasure stays.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    v.clear();
}

/// A result's status word: 0 or a negated error code.
fn status_bytes(r: Result<(), Error>) -> [u8; 8] {
    let code: i64 = match r {
        Ok(()) => 0,
        Err(e) => -e.0,
    };
    code.to_le_bytes()
}

impl WifiCard {
    pub fn new(ids: WifiIds, cx: &Context<Msg>, resource: Option<Handle>) -> WifiCard {
        WifiCard {
            ids,
            cx: cx.clone(),
            resource,
            present: false,
            nets: Vec::new(),
            picked: None,
            busy: None,
            scanned: false,
        }
    }

    /// The page is shown: the first time, look for networks.
    pub fn shown(&mut self, ui: &mut Ui<Msg>) {
        if self.present && !self.scanned && self.busy.is_none() {
            self.start(ui, Job::Scan);
        }
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, msg: WifiMsg) {
        match msg {
            WifiMsg::Scan => self.start(ui, Job::Scan),
            WifiMsg::Pick(k) => {
                let Some(n) = self.nets.get(k).copied() else {
                    return;
                };
                if n.security == w::SECURITY_OPEN {
                    self.picked = Some(n);
                    self.start(ui, Job::Join(Vec::new()));
                } else {
                    self.picked = Some(n);
                    ui.wipe_text(self.ids.password);
                    ui.set_text(
                        self.ids.ask_title,
                        &format!("Password for \u{201c}{}\u{201d}", ssid_text(ssid_of(&n))),
                    );
                    ui.set_visible(self.ids.ask, true);
                    ui.focus(self.ids.password);
                    self.show_result(ui, "", false);
                }
            }
            WifiMsg::Join => {
                if self.picked.is_none() || self.busy.is_some() {
                    return;
                }
                let psk = Vec::from(ui.text(self.ids.password).as_bytes());
                ui.wipe_text(self.ids.password);
                if !(8..=w::PSK_MAX).contains(&psk.len()) {
                    let mut psk = psk;
                    erase(&mut psk);
                    self.show_result(ui, "A WiFi password has 8 to 63 characters.", true);
                    return;
                }
                ui.set_visible(self.ids.ask, false);
                self.start(ui, Job::Join(psk));
            }
            WifiMsg::Cancel => {
                ui.wipe_text(self.ids.password);
                ui.set_visible(self.ids.ask, false);
                self.picked = None;
            }
            WifiMsg::Disconnect => self.start(ui, Job::Leave),
            WifiMsg::Power => {
                if self.busy.is_some() {
                    return;
                }
                let on = wifi::status().is_ok_and(|s| s.state == w::STATE_OFF);
                let r = self
                    .resource
                    .as_ref()
                    .and_then(|r| r.duplicate(wifi::ADMIN_RIGHTS).ok())
                    .map(|res| wifi::set_power(&res, on));
                if let Some(Err(e)) = r {
                    self.show_result(ui, wifi::error_text(e), true);
                }
                // The kernel answers at once; joining (when on) follows through the net watch.
                self.refresh(ui);
                if on {
                    self.scanned = false;
                    self.nets.clear();
                    self.start(ui, Job::Scan);
                }
            }
            WifiMsg::Forget => self.start(ui, Job::Forget),
            WifiMsg::Done => self.finish(ui),
        }
    }

    fn start(&mut self, ui: &mut Ui<Msg>, job: Job) {
        if self.busy.is_some() || !self.present {
            return;
        }
        let res = match job {
            Job::Scan => None,
            _ => match self
                .resource
                .as_ref()
                .and_then(|r| r.duplicate(wifi::ADMIN_RIGHTS).ok())
            {
                Some(r) => Some(r),
                None => return,
            },
        };
        let Ok((mine, theirs)) = Channel::create() else {
            return;
        };
        if self
            .cx
            .watch_once(&mine, signals::READABLE | signals::PEER_CLOSED, |_| {
                m(WifiMsg::Done)
            })
            .is_err()
        {
            return;
        }
        let ssid: Vec<u8> = self
            .picked
            .map(|n| ssid_of(&n).to_vec())
            .unwrap_or_default();
        let (label, work): (String, Job) = match job {
            Job::Scan => (String::from("Looking for networks\u{2026}"), Job::Scan),
            Job::Join(p) => (
                format!("Connecting to \u{201c}{}\u{201d}\u{2026}", ssid_text(&ssid)),
                Job::Join(p),
            ),
            Job::Leave => (String::from("Disconnecting\u{2026}"), Job::Leave),
            Job::Forget => (String::from("Forgetting the network\u{2026}"), Job::Forget),
        };
        // The worker gets the password (moved), the page keeps only what the job was.
        let (kind, payload) = match work {
            Job::Join(p) => (Job::Join(Vec::new()), Some(p)),
            j => (j, None),
        };
        let what = match kind {
            Job::Scan => 0,
            Job::Join(_) => 1,
            Job::Leave => 2,
            Job::Forget => 3,
        };
        let spawned = thread::spawn(move || {
            let mut out = Vec::new();
            match what {
                0 => match wifi::scan() {
                    Ok(v) => {
                        out.extend_from_slice(&status_bytes(Ok(())));
                        for n in v.iter().take(40) {
                            encode(n, &mut out);
                        }
                    }
                    Err(e) => out.extend_from_slice(&status_bytes(Err(e))),
                },
                1 => {
                    let mut psk = payload.unwrap_or_default();
                    let r = res
                        .as_ref()
                        .map_or(Err(Error::ACCESS), |r| wifi::join(r, &ssid, &psk));
                    erase(&mut psk);
                    out.extend_from_slice(&status_bytes(r.map(|_| ())));
                    out.push(matches!(r, Ok(true)) as u8);
                }
                3 => {
                    let r = res.as_ref().map_or(Err(Error::ACCESS), wifi::forget);
                    out.extend_from_slice(&status_bytes(r));
                }
                _ => {
                    let r = res.as_ref().map_or(Err(Error::ACCESS), wifi::leave);
                    out.extend_from_slice(&status_bytes(r));
                }
            }
            let _ = theirs.write(&out, &mut Vec::new());
        });
        let Ok(t) = spawned else {
            self.show_result(ui, "Could not start the WiFi operation.", true);
            return;
        };
        println!(
            "settings: wifi {}",
            ["scan", "join", "leave", "forget"][what]
        );
        self.busy = Some((kind, mine, t));
        ui.set_text(self.ids.detail, &label);
        self.controls(ui);
    }

    fn finish(&mut self, ui: &mut Ui<Msg>) {
        let Some((job, ch, t)) = self.busy.take() else {
            return;
        };
        let mut buf = Vec::new();
        let r = ch.read(&mut buf, &mut Vec::new());
        let _ = t.join();
        let code = if r.is_ok() && buf.len() >= 8 {
            i64::from_le_bytes(buf[..8].try_into().unwrap_or([0; 8]))
        } else {
            -Error::IO.0
        };
        let err = (code != 0).then_some(Error(-code));
        match job {
            Job::Scan => {
                self.scanned = true;
                match err {
                    None => {
                        self.nets = decode(&buf[8..]);
                        println!("settings: wifi scan: {} networks", self.nets.len());
                    }
                    Some(e) => {
                        self.show_result(
                            ui,
                            &format!("Scan failed: {}.", wifi::error_text(e)),
                            true,
                        );
                    }
                }
            }
            Job::Join(_) => {
                let name = self
                    .picked
                    .map(|n| ssid_text(ssid_of(&n)))
                    .unwrap_or_default();
                match err {
                    None => {
                        let saved = buf.get(8) == Some(&1);
                        println!("settings: wifi joined (saved: {saved})");
                        let text = if saved {
                            format!(
                                "Connected to \u{201c}{name}\u{201d}, and saved: it connects \
                                 again at every start."
                            )
                        } else {
                            format!(
                                "Connected to \u{201c}{name}\u{201d}. Not saved (no /data disk): \
                                 connect again after a restart."
                            )
                        };
                        self.show_result(ui, &text, false);
                    }
                    Some(e) => {
                        println!("settings: wifi join failed: {:?}", e);
                        self.show_result(
                            ui,
                            &format!(
                                "Could not connect to \u{201c}{name}\u{201d}: {}.",
                                wifi::error_text(e)
                            ),
                            true,
                        );
                    }
                }
                self.picked = None;
            }
            Job::Leave => self.show_result(
                ui,
                "Disconnected. The saved network is joined again at the next start (Forget \
                 removes it).",
                false,
            ),
            Job::Forget => self.show_result(ui, "Forgotten: the password is deleted.", false),
        }
        self.refresh(ui);
    }

    fn show_result(&mut self, ui: &mut Ui<Msg>, text: &str, error: bool) {
        let (show, hide) = if error {
            (self.ids.result_error, self.ids.result)
        } else {
            (self.ids.result, self.ids.result_error)
        };
        ui.set_text(show, text);
        ui.set_visible(show, !text.is_empty());
        ui.set_visible(hide, false);
    }

    /// Re-reads the radio's state (the net watch fired, or a job ended) and shows it.
    pub fn refresh(&mut self, ui: &mut Ui<Msg>) {
        let st = wifi::status().unwrap_or_default();
        self.present = st.state != w::STATE_ABSENT;
        ui.set_visible(self.ids.card, self.present);
        if !self.present {
            return;
        }
        let name = ssid_text(&st.ssid[..st.ssid_len as usize]);
        let iface = vibe_rt::net::interface().ok();
        let on_wifi = iface.as_ref().is_some_and(|i| i.wireless);
        let off = st.state == w::STATE_OFF;
        ui.set_text(self.ids.power, if off { "Turn On" } else { "Turn Off" });
        ui.set_visible(self.ids.scan, !off);
        ui.set_visible(self.ids.list, !off);
        if off {
            self.nets.clear();
            self.scanned = false;
            ui.set_visible(self.ids.ask, false);
        }
        let (title, detail) = match st.state {
            w::STATE_OFF => (
                String::from("WiFi is off"),
                String::from("Turn it on to see networks; the saved one is joined again."),
            ),
            w::STATE_CONNECTED => {
                // The name under the title: the card's buttons leave the title little room.
                let mut d = format!(
                    "\u{201c}{name}\u{201d} \u{b7} channel {} \u{b7} {} signal",
                    st.channel,
                    signal_text(st.rssi).to_ascii_lowercase()
                );
                if !on_wifi {
                    d.push_str(" \u{b7} not in use: the wired connection carries the network");
                }
                (String::from("WiFi: connected"), d)
            }
            w::STATE_JOINING => (
                format!("Connecting to \u{201c}{name}\u{201d}\u{2026}"),
                String::new(),
            ),
            w::STATE_FAILED => {
                let why = match st.reason {
                    w::REASON_NOT_FOUND => "the network was not found",
                    w::REASON_AUTH => "authentication failed (wrong password?)",
                    w::REASON_TIMEOUT => "it timed out",
                    w::REASON_LOST => "the connection was lost; reconnecting",
                    _ => "it failed",
                };
                (
                    String::from("WiFi: not connected"),
                    format!("\u{201c}{name}\u{201d}: {why}"),
                )
            }
            _ if st.flags & w::STATUS_SAVED != 0 => (
                String::from("WiFi: not connected"),
                format!(
                    "Saved: \u{201c}{}\u{201d}, joined at every start.",
                    ssid_text(&st.saved_ssid[..st.saved_ssid_len as usize])
                ),
            ),
            _ => (
                String::from("WiFi: not connected"),
                String::from("Pick a network below."),
            ),
        };
        ui.set_text(self.ids.status, &title);
        if self.busy.is_none() {
            ui.set_text(self.ids.detail, &detail);
        }
        ui.set_visible(self.ids.disconnect, st.state == w::STATE_CONNECTED);
        ui.set_visible(self.ids.forget, st.flags & w::STATUS_SAVED != 0);
        let joined = (st.state == w::STATE_CONNECTED).then_some(st.ssid);
        for k in 0..ROWS {
            let n = self.nets.get(k);
            ui.set_visible(self.ids.rows[k], n.is_some());
            let Some(n) = n else { continue };
            ui.set_text(self.ids.names[k], &ssid_text(ssid_of(n)));
            ui.set_text(
                self.ids.infos[k],
                &format!(
                    "{} \u{b7} {} \u{b7} ch {}",
                    security_text(n.security),
                    signal_text(n.rssi),
                    n.channel
                ),
            );
            let this = joined.is_some_and(|s| s == n.ssid && st.ssid_len == n.ssid_len as u32);
            ui.set_text(
                self.ids.connects[k],
                if this { "Connected" } else { "Connect" },
            );
        }
        ui.set_text(
            self.ids.empty,
            match (self.scanned, self.nets.is_empty()) {
                (false, _) => "",
                (true, true) => "No networks found. Press Scan to look again.",
                (true, false) if self.nets.len() > ROWS => "Weaker networks are not listed.",
                _ => "",
            },
        );
        ui.set_text(
            self.ids.note,
            if self.resource.is_none() {
                "Connecting needs permission: open Settings from the launcher."
            } else {
                "\u{201c}Connect with\u{201d} above chooses between WiFi and the cable."
            },
        );
        self.controls(ui);
    }

    /// Buttons enabled only when they can act.
    fn controls(&mut self, ui: &mut Ui<Msg>) {
        let idle = self.busy.is_none();
        let may = idle && self.resource.is_some();
        ui.set_enabled(self.ids.scan, idle);
        ui.set_enabled(self.ids.power, may);
        ui.set_enabled(self.ids.disconnect, may);
        ui.set_enabled(self.ids.forget, may);
        ui.set_enabled(self.ids.join, may);
        let st = wifi::status().unwrap_or_default();
        for k in 0..ROWS {
            let ok = self.nets.get(k).is_some_and(|n| {
                matches!(n.security, w::SECURITY_OPEN | w::SECURITY_WPA2)
                    && !(st.state == w::STATE_CONNECTED
                        && st.ssid_len == n.ssid_len as u32
                        && st.ssid == n.ssid)
            });
            ui.set_enabled(self.ids.connects[k], may && ok);
        }
    }
}
