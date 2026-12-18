//! Remote Desktop (RDP), on the Remote Login page: the switch, the password, how to connect,
//! and the server's certificate fingerprint. The settings are `/data/etc/rdpd.conf`
//! (`vibe_rdp::conf`: the password only as a PBKDF2 hash); after a change the compositor is
//! asked to start or stop `/bin/rdpd` at once.

use alloc::format;
use alloc::string::String;

use vibe_app::Context;
use vibe_rdp::conf;
use vibe_ui::*;

use crate::Msg;
use crate::pages::setting_row;

#[derive(Clone, Debug)]
pub enum RdpMsg {
    Toggle(bool),
    Password,
}

fn msg(m: RdpMsg) -> Msg {
    Msg::Rdp(m)
}

#[derive(Default)]
pub struct RdpIds {
    switch: WidgetId,
    password: WidgetId,
    set: WidgetId,
    status: WidgetId,
    error: WidgetId,
    connect: WidgetId,
    fingerprint: WidgetId,
}

/// The card (added to the Remote Login page).
pub fn build(b: &mut Builder<'_, Msg>, ids: &mut RdpIds) {
    b.card().spacing(10).children(|b| {
        b.heading("Remote Desktop (RDP)");
        setting_row(
            b,
            "Allow Remote Desktop",
            "See and control this desktop from Windows' Remote Desktop or Remmina, over TLS.",
            |b| {
                b.switch(false)
                    .on_toggle(|on| msg(RdpMsg::Toggle(on)))
                    .bind(&mut ids.switch);
            },
        );
        b.row().spacing(10).align_items(Align::Center).children(|b| {
            b.text_field("")
                .password()
                .placeholder("New password (6 characters or more)")
                .fill()
                .on_submit(msg(RdpMsg::Password))
                .bind(&mut ids.password);
            b.button("Set password")
                .on_click(msg(RdpMsg::Password))
                .bind(&mut ids.set);
        });
        b.label("").small().wrap().bind(&mut ids.status);
        b.label("")
            .tone(Tone::Danger)
            .small()
            .wrap()
            .visible(false)
            .bind(&mut ids.error);
        b.caption("").wrap().bind(&mut ids.connect);
        b.row().spacing(16).align_items(Align::Center).children(|b| {
            b.label("Certificate").dim().width(120);
            b.label("").mono().wrap().fill().bind(&mut ids.fingerprint);
        });
    });
}

pub struct RdpPage {
    ids: RdpIds,
}

fn read_conf() -> (String, conf::Conf) {
    let text = vibe_rt::fs::read(conf::PATH)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let c = conf::parse(&text);
    (text, c)
}

fn fingerprint() -> Option<String> {
    use vibe_crypto::hash::{Hash, Sha256};
    let cert = vibe_rt::fs::read("/data/etc/rdp/cert.der").ok()?;
    let mut h = Sha256::new();
    h.update(&cert);
    let d = h.finalize();
    let parts: alloc::vec::Vec<String> = d.iter().map(|b| format!("{b:02X}")).collect();
    Some(parts.join(":"))
}

/// The address to give a client: the network's, else "this computer's address".
fn address() -> String {
    vibe_rt::net::interface()
        .ok()
        .and_then(|i| i.addr)
        .map(|(a, _)| format!("{a}"))
        .unwrap_or_else(|| String::from("this computer's address"))
}

impl RdpPage {
    pub fn new(ids: RdpIds) -> RdpPage {
        RdpPage { ids }
    }

    /// Shows the file's state.
    pub fn refresh(&mut self, ui: &mut Ui<Msg>) {
        let (_, c) = read_conf();
        ui.set_checked(self.ids.switch, c.enabled);
        ui.set_text(
            self.ids.status,
            if c.password.is_some() {
                "A password is set."
            } else {
                "No password yet: nobody can log in until one is set."
            },
        );
        ui.set_text(
            self.ids.connect,
            &format!(
                "Connect to {} (port 3389) with any user name and this password. The client \
                 asks you to accept the certificate once: compare its fingerprint with this one.",
                address()
            ),
        );
        ui.set_text(
            self.ids.fingerprint,
            &fingerprint().unwrap_or_else(|| String::from("made when the server first starts")),
        );
    }

    fn save(&mut self, ui: &mut Ui<Msg>, cx: &Context<Msg>, enabled: Option<bool>, pw: Option<&str>) {
        let (text, _) = read_conf();
        let new = conf::edit(&text, enabled, pw);
        let _ = vibe_rt::fs::create_dir_all("/data/etc");
        let tmp = format!("{}.new", conf::PATH);
        let ok = vibe_rt::fs::write(&tmp, new.as_bytes()).is_ok()
            && vibe_rt::fs::rename(&tmp, conf::PATH).is_ok();
        if !ok {
            ui.set_text(self.ids.error, "Could not save the settings (is /data there?)");
            ui.set_visible(self.ids.error, true);
            return;
        }
        ui.set_visible(self.ids.error, false);
        cx.reload_remote_desktop();
        self.refresh(ui);
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, cx: &Context<Msg>, m: RdpMsg) {
        match m {
            RdpMsg::Toggle(on) => {
                vibe_rt::println!("settings: remote desktop {}", if on { "on" } else { "off" });
                self.save(ui, cx, Some(on), None);
            }
            RdpMsg::Password => {
                let p = String::from(ui.text(self.ids.password));
                ui.wipe_text(self.ids.password);
                if p.chars().count() < conf::MIN_PASSWORD {
                    ui.set_text(self.ids.error, "The password needs 6 characters or more.");
                    ui.set_visible(self.ids.error, true);
                    return;
                }
                let mut salt = [0u8; 16];
                if vibe_rt::random::fill(&mut salt).is_err() {
                    ui.set_text(self.ids.error, "No random numbers on this machine: cannot set a password.");
                    ui.set_visible(self.ids.error, true);
                    return;
                }
                let h = conf::hash(&p, &salt);
                vibe_rt::println!("settings: remote desktop password set");
                self.save(ui, cx, None, Some(&h));
            }
        }
    }
}
