//! Bay's dock and menus. The dock shows apps, not windows: the pinned ones
//! ([`vibe_proto::Settings::dock_pins`], launcher names), then every other app with a window,
//! each window under the app its client was launched as (else the launcher entry with the
//! client's name, else a tile of its own). Clicking a tile starts a pinned app that has no
//! window, brings an app's windows forward, cycles through them when it is already in front, or
//! minimizes its only window. Its right-click menu, the top bar's app and Window menus and the
//! Control Centre are [`Popup`]s whose rows are built here and whose actions run here.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use vibe_gfx::Rect;
use vibe_ui::Icon;

use crate::appicon::Tile;
use crate::engine::Engine;
use crate::popup::{Act, Kind, Mark, Row};
use crate::shell::{DockSlot, PanelHit};
use crate::window::Window;
use crate::{ClientId, Mode};

/// Dock keys: an apps-list index, or this bit plus a client id for a client no entry matches.
pub(crate) const CLIENT_KEY: u32 = 0x8000_0000;

/// One app in the dock.
pub(crate) struct DockItem {
    pub key: u32,
    pub app: Option<usize>,
    pub name: String,
    pub icon: Icon,
    /// Its windows, bottom to top.
    pub wins: Vec<u32>,
    pub pinned: bool,
}

impl Engine {
    /// The apps-list entry client `c` belongs to: the one it was launched as, else the one
    /// named like it.
    pub(crate) fn app_of_client(&self, c: ClientId) -> Option<usize> {
        let cl = self.clients.iter().find(|x| x.id == c)?;
        if let Some(cmd) = &cl.app
            && let Some(k) = self.apps.iter().position(|a| &a.command == cmd)
        {
            return Some(k);
        }
        // Named like an entry, or like one followed by a detail ("Files — /home").
        let named = |a: &crate::AppEntry| {
            let (n, c) = (a.name.as_bytes(), cl.name.as_bytes());
            c.len() >= n.len()
                && c[..n.len()].eq_ignore_ascii_case(n)
                && (c.len() == n.len() || matches!(c[n.len()], b' ' | b':' | b'-'))
        };
        self.apps.iter().position(named)
    }

    pub(crate) fn dock_key(&self, w: &Window) -> u32 {
        match self.app_of_client(w.client) {
            Some(k) => k as u32,
            None => CLIENT_KEY | w.client.0,
        }
    }

    /// The pinned apps' indices, in dock order (unknown names skipped, no duplicates).
    pub(crate) fn pinned_apps(&self) -> Vec<usize> {
        let mut v = Vec::new();
        for name in self.dock_pins.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if let Some(k) = self.apps.iter().position(|a| a.name.eq_ignore_ascii_case(name))
                && !v.contains(&k)
            {
                v.push(k);
            }
        }
        v
    }

    pub(crate) fn dock_items(&self) -> Vec<DockItem> {
        let mut items: Vec<DockItem> = self
            .pinned_apps()
            .into_iter()
            .map(|k| DockItem { key: k as u32, app: Some(k), name: self.apps[k].name.clone(), icon: self.apps[k].icon, wins: Vec::new(), pinned: true })
            .collect();
        // Apps not pinned join in the order their first window appeared.
        let mut by_seq: Vec<&Window> = self.wins.iter().filter(|w| w.in_taskbar()).collect();
        by_seq.sort_by_key(|w| w.seq);
        for w in by_seq {
            let key = self.dock_key(w);
            if items.iter().any(|i| i.key == key) {
                continue;
            }
            let app = (key & CLIENT_KEY == 0).then_some(key as usize);
            let (name, icon) = match app {
                Some(k) => (self.apps[k].name.clone(), self.apps[k].icon),
                None => (self.clients.iter().find(|c| c.id == w.client).map_or_else(String::new, |c| c.name.clone()), w.icon),
            };
            items.push(DockItem { key, app, name, icon, wins: Vec::new(), pinned: false });
        }
        for w in self.wins.iter().filter(|w| w.in_taskbar()) {
            let key = self.dock_key(w);
            if let Some(i) = items.iter_mut().find(|i| i.key == key) {
                i.wins.push(w.id);
            }
        }
        items
    }

    /// The dock item of the focused window.
    pub(crate) fn focused_item(&self) -> Option<DockItem> {
        let f = self.focus?;
        self.dock_items().into_iter().find(|i| i.wins.contains(&f))
    }

    /// Re-lays out the dock from the apps and windows (Bay).
    pub(crate) fn rebuild_dock(&mut self) {
        let slots: Vec<DockSlot> = self
            .dock_items()
            .into_iter()
            .map(|it| {
                let minimized = |id: &u32| self.idx(*id).is_some_and(|i| self.wins[i].minimized);
                DockSlot {
                    key: it.key,
                    tile: Tile::App(it.icon),
                    running: !it.wins.is_empty(),
                    focused: self.focus.is_some_and(|f| it.wins.contains(&f)),
                    dim: !it.wins.is_empty() && it.wins.iter().all(minimized),
                    label: it.name,
                }
            })
            .collect();
        let old = self.panel.rect;
        self.panel.layout_dock(slots);
        if self.panel.rect != old {
            let reach = self.overlay_reach();
            self.damage.add(old.outset(reach));
            self.damage.add(self.panel.rect.outset(reach));
        }
    }

    /// A middle click on dock tile `key`: another window of the app (a `single` app's one
    /// comes forward instead, as when the launcher starts it).
    pub(crate) fn dock_new_instance(&mut self, key: u32) {
        if key & CLIENT_KEY == 0 && (key as usize) < self.apps.len() {
            self.start_app(key as usize);
        }
    }

    /// A click on dock tile `key`.
    pub(crate) fn dock_click(&mut self, key: u32) {
        let Some(item) = self.dock_items().into_iter().find(|i| i.key == key) else { return };
        if item.wins.is_empty() {
            if let Some(k) = item.app {
                self.start_app(k);
            }
            return;
        }
        let shown: Vec<u32> = item.wins.iter().copied().filter(|&id| self.idx(id).is_some_and(|i| !self.wins[i].minimized)).collect();
        let top = self.wins.iter().rev().find(|w| w.interactive()).map(|w| w.id);
        let in_front = self.focus.is_some_and(|f| item.wins.contains(&f)) && top == self.focus;
        if in_front {
            if shown.len() > 1 {
                // Already in front: the next of its windows (the lowest one comes up).
                self.activate(shown[0]);
            } else if let Some(f) = self.focus {
                self.minimize(f);
            }
        } else if let Some(&id) = shown.last() {
            // Its windows come forward, the most recent last (so it is on top and focused).
            for &w in &shown {
                self.raise(w);
            }
            self.activate(id);
        } else if let Some(&id) = item.wins.last() {
            self.activate(id);
        }
    }

    // ---- popups ------------------------------------------------------------------------------

    /// Opens popup `kind` under / over `anchor` (screen), closing every other popup.
    pub(crate) fn open_popup(&mut self, kind: Kind, anchor: Rect) {
        self.close_menu();
        self.close_calendar();
        self.close_launcher();
        self.close_popup();
        let rows = self.build_rows(kind);
        let centre = matches!(kind, Kind::Dock(_));
        let look = self.look;
        self.popup.show(kind, rows, anchor, self.screen, &look, centre);
        self.damage.add(self.popup.rect.outset(self.overlay_reach()));
        self.dirty_panel();
        self.refresh_pointer();
    }

    pub(crate) fn close_popup(&mut self) {
        if self.popup.open {
            self.popup.open = false;
            self.damage.add(self.popup.rect.outset(self.overlay_reach()));
            self.dirty_panel();
        }
    }

    /// Rebuilds the open popup's rows (a switch changed) in place.
    pub(crate) fn refresh_popup(&mut self) {
        if !self.popup.open {
            return;
        }
        let kind = self.popup.kind;
        let rows = self.build_rows(kind);
        if rows.len() == self.popup.rows.len() {
            self.popup.rows = rows;
            self.popup.dirty = true;
            self.damage.add(self.popup.rect);
            return;
        }
        // Another shape (the WiFi menu after its switch, a cable plugged in): the top bar's
        // menus open again in place under their icon; the others close.
        let anchor = match kind {
            Kind::Wifi => self.panel.item_screen(PanelHit::Net),
            Kind::Wired => self.panel.item_screen(PanelHit::Wired),
            Kind::Control => self.panel.item_screen(PanelHit::Control),
            _ => None,
        };
        match anchor {
            Some(a) => self.open_popup(kind, a),
            None => self.close_popup(),
        }
    }

    /// Toggles popup `kind` from top-bar item `h`.
    pub(crate) fn toggle_popup(&mut self, kind: Kind, h: PanelHit) {
        if self.popup.open && self.popup.kind == kind {
            self.close_popup();
        } else if let Some(r) = self.panel.item_screen(h) {
            self.open_popup(kind, r);
        }
    }

    fn build_rows(&self, kind: Kind) -> Vec<Row> {
        match kind {
            Kind::Control => self.control_rows(),
            Kind::App => self.app_rows(),
            Kind::Window => self.window_rows(),
            Kind::Sound => self.sound_rows(),
            Kind::Wifi => self.wifi_rows(),
            Kind::Wired => self.wired_rows(),
            Kind::Dock(key) => self.dock_rows(key),
        }
    }

    /// The WiFi icon's menu: the switch, then the connection (its name and signal, the
    /// address when it carries the network), then the way to the settings.
    fn wifi_rows(&self) -> Vec<Row> {
        let Some(w) = &self.net.wifi else { return Vec::new() };
        let mut rows = alloc::vec![
            Row::item("Wi-Fi", Act::WifiPower(!w.on)).mark(Mark::Switch(w.on)),
            Row::Sep,
        ];
        if !w.on {
            rows.push(Row::item("Wi-Fi is off", Act::Nothing));
        } else if w.connected {
            rows.push(Row::Heading(String::from("Connected")));
            rows.push(
                Row::item(w.ssid.clone(), Act::NetworkSettings)
                    .with_icon(Icon::Wifi)
                    .mark(Mark::Text(String::from(signal_name(w.rssi)))),
            );
            if self.net.wireless
                && let Some(a) = self.net.addr
            {
                rows.push(Row::item("Address", Act::Nothing).mark(Mark::Text(ip_text(a))));
            } else if self.net.wired == Some(true) {
                rows.push(Row::item("Not in use: the cable carries the network", Act::Nothing));
            }
        } else if w.joining {
            rows.push(Row::item(format!("Connecting to {}…", w.ssid), Act::Nothing).with_icon(Icon::Wifi));
        } else {
            rows.push(Row::item("Not connected", Act::Nothing).with_icon(Icon::Wifi));
        }
        if self.apps.iter().any(|a| a.icon == Icon::Settings) {
            rows.push(Row::Sep);
            rows.push(Row::item("Wi-Fi Settings…", Act::NetworkSettings));
        }
        rows
    }

    /// The wired network icon's menu: the cable's state and, when it carries the network, the
    /// address.
    fn wired_rows(&self) -> Vec<Row> {
        let n = &self.net;
        let mut rows = alloc::vec![Row::Heading(String::from("Ethernet"))];
        let state = match n.wired {
            Some(true) => "Connected",
            _ => "Cable unplugged",
        };
        rows.push(Row::item(state, Act::Nothing).with_icon(Icon::Network));
        if n.wired == Some(true) {
            match n.addr.filter(|_| !n.wireless) {
                Some(a) => rows.push(Row::item("Address", Act::Nothing).mark(Mark::Text(ip_text(a)))),
                None if n.wireless => rows.push(Row::item("Not in use: WiFi carries the network", Act::Nothing)),
                None => rows.push(Row::item("Waiting for an address…", Act::Nothing)),
            }
        }
        if self.apps.iter().any(|a| a.icon == Icon::Settings) {
            rows.push(Row::Sep);
            rows.push(Row::item("Network Settings…", Act::NetworkSettings));
        }
        rows
    }

    fn control_rows(&self) -> Vec<Row> {
        let n = &self.net;
        let net = match (n.present, n.up, n.addr) {
            (false, _, _) => String::from("No device"),
            (true, false, _) => String::from("Not connected"),
            (true, true, Some([a, b, c, d])) => format!("{}  {}.{}.{}.{}", if n.wireless { "WiFi" } else { "Wired" }, a, b, c, d),
            (true, true, None) => String::from(if n.wireless { "WiFi" } else { "Wired" }),
        };
        let has_settings = self.apps.iter().any(|a| a.icon == Icon::Settings);
        let mut rows = alloc::vec![
            Row::item("Network", Act::OpenIcon(Icon::Settings))
                .with_icon(if n.wireless { Icon::Wifi } else { Icon::Network })
                .mark(Mark::Text(net))
                .enabled(has_settings),
            Row::Sep,
            Row::item("Dark appearance", Act::Dark).with_icon(Icon::Moon).mark(Mark::Switch(self.look.dark)),
            Row::item("Reduce motion", Act::Motion).with_icon(Icon::Eye).mark(Mark::Switch(self.reduce_motion)),
            Row::item("Keyboard", Act::Layout).with_icon(Icon::Edit).mark(Mark::Text(String::from(self.kbd.layout().short_name()))),
            Row::item("Window style", Act::Style).with_icon(Icon::Grid).mark(Mark::Text(String::from("Bay"))),
            Row::Sep,
            Row::Heading(format!("Sound  {} %", self.volume)),
            Row::Slider { icon: if self.volume == 0 { Icon::VolumeMute } else { Icon::Volume }, value: self.volume, act: Act::Volume },
            Row::item("Output", Act::NextOutput).with_icon(Icon::Volume).mark(Mark::Text(String::from(output_name(self.sound_output)))),
        ];
        if has_settings {
            rows.push(Row::Sep);
            rows.push(Row::item("System Settings…", Act::OpenIcon(Icon::Settings)).with_icon(Icon::Settings));
        }
        rows
    }

    /// The speaker icon's menu: the volume, then every output with a check on the current one.
    fn sound_rows(&self) -> Vec<Row> {
        let mut rows = alloc::vec![
            Row::Heading(format!("Sound  {} %", self.volume)),
            Row::Slider { icon: if self.volume == 0 { Icon::VolumeMute } else { Icon::Volume }, value: self.volume, act: Act::Volume },
            Row::Sep,
            Row::Heading(String::from("Output")),
        ];
        for o in [
            vibe_proto::SOUND_AUTO,
            vibe_proto::SOUND_HEADPHONES,
            vibe_proto::SOUND_HDMI,
            vibe_proto::SOUND_BLUETOOTH,
            vibe_proto::SOUND_REMOTE,
        ] {
            rows.push(Row::item(output_name(o), Act::Output(o)).mark(Mark::Check(self.sound_output == o)));
        }
        if self.apps.iter().any(|a| a.icon == Icon::Settings) {
            rows.push(Row::Sep);
            rows.push(Row::item("Sound Settings…", Act::OpenIcon(Icon::Settings)));
        }
        rows
    }

    fn app_rows(&self) -> Vec<Row> {
        let Some(item) = self.focused_item() else {
            let mut rows = Vec::new();
            if self.apps.iter().any(|a| a.icon == Icon::Info) {
                rows.push(Row::item(format!("About {}", self.launcher.footer.0), Act::OpenIcon(Icon::Info)));
            }
            if self.apps.iter().any(|a| a.icon == Icon::Settings) {
                rows.push(Row::item("System Settings…", Act::OpenIcon(Icon::Settings)));
            }
            return rows;
        };
        let mut rows = Vec::new();
        if let Some(k) = item.app {
            rows.push(if item.pinned { Row::item("Remove from Dock", Act::Unpin(k)) } else { Row::item("Keep in Dock", Act::Pin(k)) });
            rows.push(Row::Sep);
        }
        rows.push(Row::item(format!("Hide {}", item.name), Act::Hide(item.key)));
        rows.push(Row::item("Hide Others", Act::HideOthers(item.key)));
        rows.push(Row::Sep);
        rows.push(Row::item(format!("Quit {}", item.name), Act::Quit(item.key)));
        rows
    }

    fn window_rows(&self) -> Vec<Row> {
        let f = self.focus.filter(|&id| self.idx(id).is_some_and(|i| self.wins[i].kind == vibe_proto::WindowKind::Normal));
        let mode = f.and_then(|id| self.idx(id)).map(|i| self.wins[i].mode);
        let on = f.is_some();
        let id = f.unwrap_or(0);
        let mut rows = alloc::vec![
            Row::item("Minimize", Act::Minimize(id)).with_icon(Icon::Minimize).enabled(on),
            Row::item(if mode == Some(Mode::Maximized) { "Restore" } else { "Zoom" }, Act::Zoom(id)).with_icon(Icon::Maximize).enabled(on),
            Row::item("Tile Left", Act::TileLeft(id)).with_icon(Icon::ChevronLeft).enabled(on),
            Row::item("Tile Right", Act::TileRight(id)).with_icon(Icon::ChevronRight).enabled(on),
            Row::Sep,
            Row::item("Close Window", Act::Close(id)).with_icon(Icon::Close).enabled(on),
        ];
        if let Some(item) = self.focused_item() {
            rows.push(Row::Sep);
            for &w in item.wins.iter().rev() {
                if let Some(i) = self.idx(w) {
                    rows.push(Row::item(self.wins[i].title.clone(), Act::Focus(w)).mark(Mark::Check(self.focus == Some(w))));
                }
            }
        }
        rows
    }

    fn dock_rows(&self, key: u32) -> Vec<Row> {
        let Some(item) = self.dock_items().into_iter().find(|i| i.key == key) else { return Vec::new() };
        let mut rows = Vec::new();
        for &w in item.wins.iter().rev() {
            if let Some(i) = self.idx(w) {
                rows.push(Row::item(self.wins[i].title.clone(), Act::Focus(w)).mark(Mark::Check(self.focus == Some(w))));
            }
        }
        if !rows.is_empty() {
            rows.push(Row::Sep);
        }
        if let Some(k) = item.app {
            if item.wins.is_empty() {
                rows.push(Row::item("Open", Act::Open(k)));
            }
            rows.push(if item.pinned { Row::item("Remove from Dock", Act::Unpin(k)) } else { Row::item("Keep in Dock", Act::Pin(k)) });
        }
        if !item.wins.is_empty() {
            rows.push(Row::item("Hide", Act::Hide(item.key)));
            rows.push(Row::item("Quit", Act::Quit(item.key)));
        }
        rows
    }

    /// Popup row `i` was chosen.
    pub(crate) fn popup_activate(&mut self, i: usize) {
        let Some(row) = self.popup.rows.get(i).cloned() else { return };
        let act = match row {
            crate::popup::Row::Item { act, enabled: true, .. } => act,
            crate::popup::Row::Slider { act, .. } => act,
            _ => return,
        };
        use vibe_proto::Setting;
        let wins_of = |e: &Engine, key: u32| e.dock_items().into_iter().find(|i| i.key == key).map_or_else(Vec::new, |i| i.wins);
        match act {
            Act::Dark => {
                let d = !self.look.dark;
                self.change_setting(Setting::Dark(d));
                self.refresh_popup();
            }
            Act::Motion => {
                let m = !self.reduce_motion;
                self.change_setting(Setting::ReduceMotion(m));
                self.refresh_popup();
            }
            Act::Layout => {
                let l = self.kbd.layout().next();
                self.change_setting(Setting::Layout(l.code().into()));
                self.refresh_popup();
            }
            Act::Style => {
                self.close_popup();
                self.change_setting(Setting::WindowStyle(vibe_proto::WINDOW_LAGOON));
            }
            Act::Volume => {
                let v = self.popup.slider_value(i, self.pointer.x);
                self.change_setting(Setting::Volume(v));
                self.refresh_popup();
            }
            Act::Output(o) => {
                self.change_setting(Setting::SoundOutput(o));
                self.refresh_popup();
            }
            Act::WifiPower(on) => {
                self.actions.push_back(crate::HostAction::WifiPower { on });
                // The switch shows the new position now; the network watch confirms it.
                if let Some(w) = self.net.wifi.as_mut() {
                    w.on = on;
                    if !on {
                        w.connected = false;
                        w.joining = false;
                    }
                }
                self.dirty_panel_item(crate::shell::PanelHit::Net);
                self.refresh_popup();
            }
            Act::Nothing => {}
            Act::NextOutput => {
                let o = (self.sound_output + 1) % (vibe_proto::SOUND_LAST + 1);
                self.change_setting(Setting::SoundOutput(o));
                self.refresh_popup();
            }
            Act::Open(k) => {
                self.close_popup();
                self.start_app(k);
            }
            Act::NetworkSettings => {
                self.close_popup();
                if let Some(k) = self.apps.iter().position(|a| a.icon == Icon::Settings) {
                    // Settings' sections: Appearance, Display, Sound, Network...
                    self.start_app_with(k, &["--page", "3"]);
                }
            }
            Act::OpenIcon(icon) => {
                self.close_popup();
                if let Some(k) = self.apps.iter().position(|a| a.icon == icon) {
                    self.start_app(k);
                }
            }
            Act::Focus(id) => {
                self.close_popup();
                self.activate(id);
            }
            Act::Minimize(id) => {
                self.close_popup();
                self.minimize(id);
            }
            Act::Zoom(id) => {
                self.close_popup();
                let m = self.idx(id).map(|i| self.wins[i].mode);
                self.set_mode(id, if m == Some(Mode::Maximized) { Mode::Normal } else { Mode::Maximized });
            }
            Act::TileLeft(id) => {
                self.close_popup();
                self.set_mode(id, Mode::TiledLeft);
            }
            Act::TileRight(id) => {
                self.close_popup();
                self.set_mode(id, Mode::TiledRight);
            }
            Act::Close(id) => {
                self.close_popup();
                self.request_close(id);
            }
            Act::Hide(key) => {
                self.close_popup();
                for id in wins_of(self, key) {
                    self.minimize(id);
                }
            }
            Act::HideOthers(key) => {
                self.close_popup();
                let keep = wins_of(self, key);
                let others: Vec<u32> = self.wins.iter().filter(|w| w.in_taskbar() && !keep.contains(&w.id)).map(|w| w.id).collect();
                for id in others {
                    self.minimize(id);
                }
            }
            Act::Quit(key) => {
                self.close_popup();
                for id in wins_of(self, key) {
                    self.request_close(id);
                }
            }
            Act::Pin(k) | Act::Unpin(k) => {
                self.close_popup();
                let mut pins: Vec<usize> = self.pinned_apps();
                match act {
                    Act::Pin(_) if !pins.contains(&k) => pins.push(k),
                    Act::Unpin(_) => pins.retain(|&p| p != k),
                    _ => {}
                }
                let names: Vec<&str> = pins.iter().map(|&p| self.apps[p].name.as_str()).collect();
                self.change_setting(Setting::DockPins(names.join(",")));
            }
        }
    }
}

/// What Bay calls a sound output (`vibe_proto::SOUND_*`).
fn output_name(o: u8) -> &'static str {
    match o {
        vibe_proto::SOUND_HEADPHONES => "Headphone jack",
        vibe_proto::SOUND_HDMI => "HDMI",
        vibe_proto::SOUND_BLUETOOTH => "Bluetooth",
        vibe_proto::SOUND_REMOTE => "Remote desktop",
        _ => "Automatic",
    }
}

/// A signal strength in words (dBm as the radio reports it; 0: unknown).
fn signal_name(rssi: i32) -> &'static str {
    match rssi {
        0 => "",
        r if r >= -55 => "Excellent",
        r if r >= -67 => "Good",
        r if r >= -78 => "Fair",
        _ => "Weak",
    }
}

fn ip_text([a, b, c, d]: [u8; 4]) -> String {
    format!("{a}.{b}.{c}.{d}")
}
