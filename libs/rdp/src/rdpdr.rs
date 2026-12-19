//! The device redirection channel, `rdpdr` (MS-RDPEFS), only as far as clients need it for
//! sound: Windows' client starts its audio channel once this one is initialised. No device is
//! taken: every device the client announces is refused.
//!
//! [`Rdpdr`] is the server's side: Server Announce -> Client Announce Reply and Client Name
//! -> our capabilities (general only) and Client ID Confirm -> the client's capabilities:
//! [`Rdpdr::is_ready`]. A Device List Announce is answered device by device with "not
//! supported".

use alloc::vec::Vec;

use crate::wire::{Put, Reader, Res};

/// The channel's name.
pub const NAME: &str = "rdpdr";

const CORE: u16 = 0x4472;
const SERVER_ANNOUNCE: u16 = 0x496e;
const CLIENTID_CONFIRM: u16 = 0x4343;
const CLIENT_NAME: u16 = 0x434e;
const SERVER_CAPABILITY: u16 = 0x5350;
const CLIENT_CAPABILITY: u16 = 0x4350;
const DEVICELIST_ANNOUNCE: u16 = 0x4441;
const DEVICE_REPLY: u16 = 0x6472;
const STATUS_NOT_SUPPORTED: u32 = 0xc000_00bb;
const VERSION_MAJOR: u16 = 1;
const VERSION_MINOR: u16 = 0x000c;
const CLIENT_ID: u32 = 1;
/// Devices answered from one announce (more are not read).
const MAX_DEVICES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// Announce sent: waiting for the client's name.
    Announced,
    /// Our capabilities sent: waiting for the client's.
    Capabilities,
    Ready,
}

pub struct Rdpdr {
    state: State,
}

fn header(packet: u16) -> Vec<u8> {
    let mut v = Vec::new();
    v.u16(CORE);
    v.u16(packet);
    v
}

impl Default for Rdpdr {
    fn default() -> Self {
        Self::new()
    }
}

impl Rdpdr {
    pub fn new() -> Rdpdr {
        Rdpdr { state: State::Idle }
    }

    /// The first message: Server Announce.
    pub fn start(&mut self) -> Vec<u8> {
        self.state = State::Announced;
        let mut v = header(SERVER_ANNOUNCE);
        v.u16(VERSION_MAJOR);
        v.u16(VERSION_MINOR);
        v.u32(CLIENT_ID);
        v
    }

    /// The handshake is done (the client's capabilities came).
    pub fn is_ready(&self) -> bool {
        self.state == State::Ready
    }

    /// A message from the client; returns the messages to send back.
    pub fn message(&mut self, m: &[u8]) -> Res<Vec<Vec<u8>>> {
        let mut r = Reader::new(m);
        if r.u16()? != CORE {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        match r.u16()? {
            CLIENT_NAME if self.state == State::Announced => {
                // Capabilities: the general set only (version 2, 44 bytes).
                let mut caps = header(SERVER_CAPABILITY);
                caps.u16(1);
                caps.u16(0);
                caps.u16(1); // CAP_GENERAL_TYPE
                caps.u16(44);
                caps.u32(2);
                caps.u32(0); // osType
                caps.u32(0); // osVersion
                caps.u16(VERSION_MAJOR);
                caps.u16(VERSION_MINOR);
                caps.u32(0xffff); // ioCode1: every request
                caps.u32(0); // ioCode2
                caps.u32(0x3); // device remove PDUs, client display name
                caps.u32(0); // extraFlags1
                caps.u32(0); // extraFlags2
                caps.u32(0); // SpecialTypeDeviceCap
                out.push(caps);
                let mut confirm = header(CLIENTID_CONFIRM);
                confirm.u16(VERSION_MAJOR);
                confirm.u16(VERSION_MINOR);
                confirm.u32(CLIENT_ID);
                out.push(confirm);
                self.state = State::Capabilities;
            }
            CLIENT_CAPABILITY if self.state == State::Capabilities => self.state = State::Ready,
            DEVICELIST_ANNOUNCE => {
                let n = r.u32()? as usize;
                for _ in 0..n.min(MAX_DEVICES) {
                    r.skip(4)?; // DeviceType
                    let id = r.u32()?;
                    r.skip(8)?; // PreferredDosName
                    let len = r.u32()? as usize;
                    r.skip(len)?;
                    let mut reply = header(DEVICE_REPLY);
                    reply.u32(id);
                    reply.u32(STATUS_NOT_SUPPORTED);
                    out.push(reply);
                }
            }
            _ => {}
        }
        Ok(out)
    }
}
