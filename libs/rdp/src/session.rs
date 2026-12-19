//! One client's RDP session, server side: the connection sequence, the capability exchange,
//! then input in and screen updates out. Pure: bytes in ([`Session::input`]), bytes out
//! ([`Session::output`]) and [`Event`]s. TLS is the caller's: after [`Event::StartTls`] every
//! byte in and out goes through it.
//!
//! ```text
//! X.224 Connection Request ─▶ Confirm (TLS selected) ─▶ [TLS] ─▶ MCS Connect Initial/Response
//!   ─▶ Erect Domain, Attach User, Channel Joins ─▶ Client Info (credentials) ─▶ licence
//!   ─▶ Demand Active / Confirm Active ─▶ Synchronize, Control, Font List/Map ─▶ active
//! ```

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use crate::connect::{self, ClientData, ClientInfo, Domain, IO_CHANNEL};
use crate::input::Input;
use crate::share::{self, ClientCaps, FromClient, ServerCaps};
use crate::update::{self, Frame, Rect};
use crate::wire::{self, Bad, Put, Reader, Res, TPKT_VERSION};

/// Largest PDU accepted from a client (a Client Info or Confirm Active is a few KiB; virtual
/// channel chunks 1600 bytes).
const MAX_IN_PDU: usize = 64 * 1024;
/// Largest reassembled virtual channel message accepted (clipboard text and the like).
const MAX_CHANNEL_MESSAGE: usize = 4 * 1024 * 1024;
/// Virtual channel chunk size (what we told the client).
const CHUNK: usize = 1600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    ConnectionRequest,
    McsConnect,
    Domain,
    ClientInfo,
    ConfirmActive,
    Finalising,
    Active,
    Closed,
}

/// What happened, for the server program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The X.224 confirm is in the output: send it, then run TLS on the connection.
    StartTls,
    /// The client's credentials (the password typed in its dialog, if any).
    Login(ClientInfo),
    /// The session is up: send the whole screen.
    Ready,
    Input(Vec<Input>),
    /// Repaint these areas.
    Refresh(Vec<Rect>),
    /// The client window is hidden (false) or visible again (true).
    Visible(bool),
    /// A whole message on a static virtual channel.
    Channel { name: String, data: Vec<u8> },
    /// The client closed the session (or refused us); nothing more will come.
    Closed(&'static str),
}

/// A static virtual channel the client asked for.
struct Channel {
    name: String,
    id: u16,
    /// A message being reassembled.
    partial: Vec<u8>,
    expect: usize,
}

pub struct Session {
    phase: Phase,
    width: u16,
    height: u16,
    requested: u32,
    client: ClientData,
    caps: ClientCaps,
    channels: Vec<Channel>,
    joined: usize,
    buf: Vec<u8>,
    out: Vec<u8>,
    events: VecDeque<Event>,
    pointer_cache_next: u16,
}

impl Session {
    /// A session for a desktop of `width x height`.
    pub fn new(width: u16, height: u16) -> Session {
        Session {
            phase: Phase::ConnectionRequest,
            width,
            height,
            requested: 0,
            client: ClientData::default(),
            caps: ClientCaps::default(),
            channels: Vec::new(),
            joined: 0,
            buf: Vec::new(),
            out: Vec::new(),
            events: VecDeque::new(),
            pointer_cache_next: 0,
        }
    }

    /// Bytes from the client (decrypted, after TLS started).
    pub fn input(&mut self, b: &[u8]) -> Res<()> {
        if self.phase == Phase::Closed {
            return Ok(());
        }
        self.buf.extend_from_slice(b);
        loop {
            let Some(n) = wire::pdu_length(&self.buf) else {
                if self.buf.len() > 8 {
                    return self.fail(Bad("unparseable header"));
                }
                return Ok(());
            };
            if !(2..=MAX_IN_PDU).contains(&n) {
                return self.fail(Bad("PDU length"));
            }
            if self.buf.len() < n {
                return Ok(());
            }
            let pdu: Vec<u8> = self.buf.drain(..n).collect();
            if let Err(e) = self.pdu(&pdu) {
                return self.fail(e);
            }
            if self.phase == Phase::Closed {
                return Ok(());
            }
        }
    }

    fn fail(&mut self, e: Bad) -> Res<()> {
        self.phase = Phase::Closed;
        self.events.push_back(Event::Closed(e.0));
        Err(e)
    }

    /// Bytes to send to the client (before [`Event::StartTls`] in the clear, after it through
    /// TLS). Taken.
    pub fn output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out)
    }

    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub fn is_active(&self) -> bool {
        self.phase == Phase::Active
    }

    /// What the client said about itself (its name, size, channels).
    pub fn client(&self) -> &ClientData {
        &self.client
    }

    fn slow(&mut self, channel: u16, payload: &[u8]) {
        let pdu = wire::x224_data(&connect::send_data_indication(channel, payload));
        self.out.extend_from_slice(&pdu);
    }

    fn pdu(&mut self, pdu: &[u8]) -> Res<()> {
        if pdu[0] != TPKT_VERSION {
            if self.phase != Phase::Active {
                return Err(Bad("fast-path input before the session is up"));
            }
            let ev = crate::input::fast_path(pdu)?;
            if !ev.is_empty() {
                self.events.push_back(Event::Input(ev));
            }
            return Ok(());
        }
        match self.phase {
            Phase::ConnectionRequest => {
                let req = connect::connection_request(pdu)?;
                let (cc, ok) = connect::connection_confirm(&req);
                self.out.extend_from_slice(&cc);
                match ok {
                    Ok(()) => {
                        self.requested = req.requested.unwrap_or(0);
                        self.phase = Phase::McsConnect;
                        self.events.push_back(Event::StartTls);
                    }
                    Err(_) => {
                        self.phase = Phase::Closed;
                        self.events
                            .push_back(Event::Closed("the client cannot do TLS without NLA"));
                    }
                }
                Ok(())
            }
            Phase::McsConnect => {
                let mcs = wire::x224_data_payload(pdu)?;
                let ud = connect::connect_initial_user_data(mcs)?;
                let blocks = connect::conference_create_request(ud)?;
                self.client = connect::client_data(blocks)?;
                if self
                    .client
                    .selected_protocol
                    .is_some_and(|p| p != connect::PROTOCOL_SSL)
                {
                    return Err(Bad("client data names another security protocol"));
                }
                self.channels = self
                    .client
                    .channels
                    .iter()
                    .enumerate()
                    .map(|(i, (name, _))| Channel {
                        name: name.clone(),
                        id: connect::FIRST_STATIC + i as u16,
                        partial: Vec::new(),
                        expect: 0,
                    })
                    .collect();
                let resp = connect::connect_response(&self.client, self.requested);
                self.out.extend_from_slice(&wire::x224_data(&resp));
                self.phase = Phase::Domain;
                Ok(())
            }
            _ => {
                let payload = wire::x224_data_payload(pdu)?;
                self.domain(payload)
            }
        }
    }

    fn domain(&mut self, payload: &[u8]) -> Res<()> {
        match connect::domain_pdu(payload)? {
            Domain::ErectDomain => Ok(()),
            Domain::AttachUser => {
                let c = connect::attach_user_confirm();
                self.out.extend_from_slice(&wire::x224_data(&c));
                Ok(())
            }
            Domain::ChannelJoin { channel } => {
                let c = connect::channel_join_confirm(channel);
                self.out.extend_from_slice(&wire::x224_data(&c));
                self.joined += 1;
                if self.phase == Phase::Domain && self.joined >= 2 + self.channels.len() {
                    self.phase = Phase::ClientInfo;
                }
                Ok(())
            }
            Domain::Disconnect => {
                self.phase = Phase::Closed;
                self.events.push_back(Event::Closed("the client disconnected"));
                Ok(())
            }
            Domain::SendData { channel, data } => {
                if channel == IO_CHANNEL {
                    self.io(data)
                } else {
                    self.channel_data(channel, data)
                }
            }
        }
    }

    fn io(&mut self, data: &[u8]) -> Res<()> {
        match self.phase {
            Phase::ClientInfo | Phase::Domain => {
                let info = connect::client_info(data)?;
                self.events.push_back(Event::Login(info));
                let lic = connect::license_valid_client();
                self.slow(IO_CHANNEL, &lic);
                let da = share::demand_active(&ServerCaps {
                    width: self.width,
                    height: self.height,
                    max_request: 4 * 1024 * 1024,
                });
                self.slow(IO_CHANNEL, &da);
                self.phase = Phase::ConfirmActive;
                Ok(())
            }
            Phase::ConfirmActive | Phase::Finalising | Phase::Active => {
                match share::from_client(data)? {
                    FromClient::ConfirmActive(c) => {
                        self.caps = c;
                        if c.bpp != 0 && c.bpp < 24 {
                            // A client that will not take 32-bit bitmaps.
                            return Err(Bad("the client wants fewer than 24 bits per pixel"));
                        }
                        self.phase = Phase::Finalising;
                    }
                    FromClient::Synchronize => {
                        let p = share::synchronize();
                        self.slow(IO_CHANNEL, &p);
                    }
                    FromClient::Control(a) => {
                        let reply = if a == share::CTRL_REQUEST_CONTROL {
                            share::CTRL_GRANTED_CONTROL
                        } else {
                            share::CTRL_COOPERATE
                        };
                        let p = share::control_pdu(reply);
                        self.slow(IO_CHANNEL, &p);
                    }
                    FromClient::FontList => {
                        let p = share::font_map();
                        self.slow(IO_CHANNEL, &p);
                        if self.phase == Phase::Finalising {
                            self.phase = Phase::Active;
                            self.events.push_back(Event::Ready);
                        }
                    }
                    FromClient::Input(ev) => {
                        if !ev.is_empty() {
                            self.events.push_back(Event::Input(ev));
                        }
                    }
                    FromClient::RefreshRect(v) => {
                        let rects = v
                            .into_iter()
                            .map(|(l, t, r, b)| Rect {
                                x: l as u32,
                                y: t as u32,
                                w: (r as u32 + 1).saturating_sub(l as u32),
                                h: (b as u32 + 1).saturating_sub(t as u32),
                            })
                            .collect();
                        self.events.push_back(Event::Refresh(rects));
                    }
                    FromClient::SuppressOutput(v) => self.events.push_back(Event::Visible(v)),
                    FromClient::Shutdown => {
                        // The user closed the client window: end the session.
                        let p = connect::disconnect_ultimatum();
                        self.out.extend_from_slice(&wire::x224_data(&p));
                        self.phase = Phase::Closed;
                        self.events.push_back(Event::Closed("the client closed the session"));
                    }
                    FromClient::PersistentKeys | FromClient::FrameAck | FromClient::Other(_) => {}
                }
                Ok(())
            }
            _ => Err(Bad("I/O channel data out of order")),
        }
    }

    /// A chunk of a static virtual channel message.
    fn channel_data(&mut self, id: u16, data: &[u8]) -> Res<()> {
        let mut r = Reader::new(data);
        let total = r.u32()? as usize;
        let flags = r.u32()?;
        let chunk = r.rest();
        let Some(ch) = self.channels.iter_mut().find(|c| c.id == id) else {
            return Ok(()); // a channel we did not give out: ignored
        };
        if total > MAX_CHANNEL_MESSAGE {
            return Err(Bad("virtual channel message too large"));
        }
        if flags & 0x01 != 0 {
            ch.partial.clear();
            ch.expect = total;
        }
        if ch.partial.len() + chunk.len() > ch.expect {
            ch.partial.clear();
            return Ok(());
        }
        ch.partial.extend_from_slice(chunk);
        if flags & 0x02 != 0 {
            let msg = core::mem::take(&mut ch.partial);
            let name = ch.name.clone();
            self.events.push_back(Event::Channel { name, data: msg });
        }
        Ok(())
    }

    /// Sends a message on static virtual channel `name` (if the client asked for it), cut in
    /// chunks. False when there is no such channel.
    pub fn send_channel(&mut self, name: &str, msg: &[u8]) -> bool {
        let Some(id) = self.channels.iter().find(|c| c.name == name).map(|c| c.id) else {
            return false;
        };
        let pieces: Vec<&[u8]> = if msg.is_empty() {
            alloc::vec![msg]
        } else {
            msg.chunks(CHUNK).collect()
        };
        let n = pieces.len();
        for (i, p) in pieces.into_iter().enumerate() {
            let mut d = Vec::with_capacity(8 + p.len());
            d.u32(msg.len() as u32);
            let flags = (i == 0) as u32 | ((i + 1 == n) as u32) << 1;
            d.u32(flags);
            d.extend_from_slice(p);
            self.slow(id, &d);
        }
        true
    }

    /// Screen updates for `damage` of `frame`.
    pub fn send_bitmaps(&mut self, frame: &Frame<'_>, damage: &[Rect]) {
        if self.phase != Phase::Active {
            return;
        }
        let max = if self.caps.max_request == 0 {
            16 * 1024
        } else {
            self.caps.max_request as usize
        };
        let mut pdus = Vec::new();
        update::bitmaps(frame, damage, max, true, &mut pdus);
        for p in pdus {
            self.out.extend_from_slice(&p);
        }
    }

    /// Whether the client takes screen-to-screen copies ([`Session::send_copy`]).
    pub fn can_copy(&self) -> bool {
        self.phase == Phase::Active && self.caps.scrblt
    }

    /// The client copies `dst`'s size from `(sx, sy)` to `dst` (only if [`Session::can_copy`]).
    pub fn send_copy(&mut self, dst: Rect, sx: u32, sy: u32) {
        if self.can_copy() {
            for p in update::scrblt(dst, sx, sy) {
                self.out.extend_from_slice(&p);
            }
        }
    }

    /// The copy and the bitmaps of `damage` in one PDU, painted together by the client
    /// ([`update::scrblt_and_bitmaps`]). False (nothing sent) when they do not fit one or the
    /// client takes no copies.
    pub fn send_copy_and_bitmaps(
        &mut self,
        frame: &Frame<'_>,
        dst: Rect,
        sx: u32,
        sy: u32,
        damage: &[Rect],
    ) -> bool {
        if !self.can_copy() {
            return false;
        }
        match update::scrblt_and_bitmaps(frame, dst, sx, sy, damage, true) {
            Some(p) => {
                self.out.extend_from_slice(&p);
                true
            }
            None => false,
        }
    }

    /// A new pointer shape (premultiplied `0xAARRGGBB`, row-major `w x h`).
    pub fn send_pointer(&mut self, hot: (u16, u16), w: u16, h: u16, px: &[u32]) {
        if self.phase != Phase::Active {
            return;
        }
        let slots = self.caps.pointer_cache.clamp(1, 25);
        let index = self.pointer_cache_next % slots;
        self.pointer_cache_next = self.pointer_cache_next.wrapping_add(1);
        for p in update::pointer(index, hot, w, h, px, self.caps.large_pointer) {
            self.out.extend_from_slice(&p);
        }
    }

    pub fn send_pointer_hidden(&mut self, hidden: bool) {
        if self.phase == Phase::Active {
            for p in update::pointer_hidden(hidden) {
                self.out.extend_from_slice(&p);
            }
        }
    }

    /// Ends the session from our side.
    pub fn close(&mut self) {
        if self.phase != Phase::Closed {
            let p = connect::disconnect_ultimatum();
            self.out.extend_from_slice(&wire::x224_data(&p));
            self.phase = Phase::Closed;
        }
    }
}
