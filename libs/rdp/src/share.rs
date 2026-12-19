//! Share control and share data PDUs (MS-RDPBCGR 2.2.8): the capability exchange (Demand
//! Active, Confirm Active), the finalisation PDUs (Synchronize, Control, Font List / Font
//! Map), slow-path input events, Refresh Rect, Suppress Output, Shutdown Request and
//! Deactivate All.

use alloc::vec::Vec;

use crate::connect::SERVER_USER;
use crate::input::Input;
use crate::wire::{Bad, Put, Reader, Res};

/// Share control PDU types (protocol version 1 in the high bits).
pub const PDU_DEMAND_ACTIVE: u16 = 0x11;
pub const PDU_CONFIRM_ACTIVE: u16 = 0x13;
pub const PDU_DEACTIVATE_ALL: u16 = 0x16;
pub const PDU_DATA: u16 = 0x17;

/// Share data PDU types (`pduType2`).
pub const DATA_UPDATE: u8 = 2;
pub const DATA_CONTROL: u8 = 20;
pub const DATA_POINTER: u8 = 27;
pub const DATA_INPUT: u8 = 28;
pub const DATA_SYNCHRONIZE: u8 = 31;
pub const DATA_REFRESH_RECT: u8 = 33;
pub const DATA_SUPPRESS_OUTPUT: u8 = 35;
pub const DATA_SHUTDOWN_REQUEST: u8 = 36;
pub const DATA_SHUTDOWN_DENIED: u8 = 37;
pub const DATA_FONT_LIST: u8 = 39;
pub const DATA_FONT_MAP: u8 = 40;
pub const DATA_PERSISTENT_KEYS: u8 = 43;
pub const DATA_FRAME_ACK: u8 = 56;

/// Control actions.
pub const CTRL_REQUEST_CONTROL: u16 = 1;
pub const CTRL_GRANTED_CONTROL: u16 = 2;
pub const CTRL_COOPERATE: u16 = 4;

/// The screen-to-screen copy's index in the order capability's support array.
const ORDER_SCRBLT: usize = 2;

/// The share id of our one share.
pub const SHARE_ID: u32 = 0x0001_03ea;

/// What we tell the client in the Demand Active PDU.
#[derive(Clone, Copy, Debug)]
pub struct ServerCaps {
    pub width: u16,
    pub height: u16,
    /// Largest reassembled fast-path update we will send (we keep to the client's own).
    pub max_request: u32,
}

/// What the client's Confirm Active says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientCaps {
    /// Bitmap capability: its desktop size and preferred depth.
    pub width: u16,
    pub height: u16,
    pub bpp: u16,
    /// Multi-fragment update: largest reassembled update it takes (0: none said).
    pub max_request: u32,
    /// It takes fast-path output (general capability extraFlags).
    pub fastpath_output: bool,
    /// Large pointers (96x96 and up).
    pub large_pointer: bool,
    /// Its pointer cache size (color pointers).
    pub pointer_cache: u16,
    /// It takes the screen-to-screen copy order (order capability, `TS_NEG_SCRBLT_INDEX`).
    pub scrblt: bool,
}

fn cap(out: &mut Vec<u8>, typ: u16, body: &[u8]) {
    out.u16(typ);
    out.u16((4 + body.len()) as u16);
    out.extend_from_slice(body);
}

/// The Demand Active PDU (share control header included).
pub fn demand_active(c: &ServerCaps) -> Vec<u8> {
    let mut caps = Vec::new();
    let mut n = 0u16;
    let mut add = |typ: u16, body: &[u8]| {
        cap(&mut caps, typ, body);
        n += 1;
    };
    // General: OS (Unix/X11), protocol version 0x200, fast-path output, long credentials,
    // no bitmap compression header, refresh rect and suppress output supported.
    let mut g = Vec::new();
    g.u16(6);
    g.u16(7);
    g.u16(0x0200);
    g.u16(0);
    g.u16(0);
    g.u16(0x0001 | 0x0004 | 0x0400);
    g.u16(0);
    g.u16(0);
    g.u16(0);
    g.push(1);
    g.push(1);
    add(1, &g);
    // Bitmap: 32 bits per pixel, the desktop size, resizing allowed, compression.
    let mut b = Vec::new();
    b.u16(32);
    b.u16(1);
    b.u16(1);
    b.u16(1);
    b.u16(c.width);
    b.u16(c.height);
    b.u16(0);
    b.u16(1);
    b.u16(1);
    b.push(0);
    b.push(0);
    b.u16(1);
    b.u16(0);
    add(2, &b);
    // Order: the screen-to-screen copy only (a dragged window's pixels move on the client).
    // Clients drop the orders a server does not list, and FreeRDP refuses those it dropped.
    let mut o = alloc::vec![0u8; 16];
    o.u32(0);
    o.u16(1);
    o.u16(20);
    o.u16(0);
    o.u16(1);
    o.u16(0);
    o.u16(0x0022);
    let mut support = [0u8; 32];
    support[ORDER_SCRBLT] = 1;
    o.extend_from_slice(&support);
    o.u16(0);
    o.u16(0);
    o.u32(0);
    o.u32(480 * 480);
    o.u16(0);
    o.u16(0);
    o.u16(0);
    o.u16(0);
    add(3, &o);
    // Pointer: color pointers, a cache of 25.
    let mut p = Vec::new();
    p.u16(1);
    p.u16(25);
    p.u16(25);
    add(8, &p);
    // Input: scancodes, extended mouse, fast-path input (both forms), Unicode.
    let mut i = Vec::new();
    i.u16(0x0001 | 0x0004 | 0x0008 | 0x0010 | 0x0020);
    i.u16(0);
    i.u32(0x0409);
    i.u32(4);
    i.u32(0);
    i.u32(12);
    i.extend_from_slice(&[0u8; 64]);
    add(13, &i);
    // Virtual channel: no compression, 1600-byte chunks.
    let mut v = Vec::new();
    v.u32(0);
    v.u32(1600);
    add(20, &v);
    // Multi-fragment update.
    let mut m = Vec::new();
    m.u32(c.max_request);
    add(26, &m);
    // Large pointer: 96x96.
    add(27, &[1, 0]);
    // Share and font.
    let mut s = Vec::new();
    s.u16(SERVER_USER);
    s.u16(0);
    add(9, &s);
    add(14, &[1, 0, 0, 0]);
    // Color cache.
    add(10, &[6, 0, 0, 0]);

    let mut body = Vec::new();
    body.u32(SHARE_ID);
    body.u16(4);
    body.u16((caps.len() + 4) as u16);
    body.extend_from_slice(b"RDP\0");
    body.u16(n);
    body.u16(0);
    body.extend_from_slice(&caps);
    body.u32(0); // session id
    control(PDU_DEMAND_ACTIVE, &body)
}

/// A share control PDU: header, then `body`.
pub fn control(typ: u16, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(6 + body.len());
    v.u16((6 + body.len()) as u16);
    v.u16(typ);
    v.u16(SERVER_USER);
    v.extend_from_slice(body);
    v
}

/// A share data PDU of type `typ2` with `body`.
pub fn data(typ2: u8, body: &[u8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(12 + body.len());
    d.u32(SHARE_ID);
    d.push(0);
    d.push(1); // STREAM_LOW
    d.u16((4 + body.len()) as u16);
    d.push(typ2);
    d.push(0);
    d.u16(0);
    d.extend_from_slice(body);
    control(PDU_DATA, &d)
}

/// Synchronize (to the client's user).
pub fn synchronize() -> Vec<u8> {
    let mut b = Vec::new();
    b.u16(1);
    b.u16(SERVER_USER);
    data(DATA_SYNCHRONIZE, &b)
}

/// Control: `action`, with the grant and control ids a server uses.
pub fn control_pdu(action: u16) -> Vec<u8> {
    let mut b = Vec::new();
    b.u16(action);
    if action == CTRL_GRANTED_CONTROL {
        b.u16(crate::connect::CLIENT_USER);
        b.u32(0x03ea);
    } else {
        b.u16(0);
        b.u32(0);
    }
    data(DATA_CONTROL, &b)
}

/// Font Map: no fonts (the answer to Font List).
pub fn font_map() -> Vec<u8> {
    let mut b = Vec::new();
    b.u16(0);
    b.u16(0);
    b.u16(0x0003);
    b.u16(4);
    data(DATA_FONT_MAP, &b)
}

/// Deactivate All (before a new Demand Active).
pub fn deactivate_all() -> Vec<u8> {
    let mut b = Vec::new();
    b.u32(SHARE_ID);
    b.u16(1);
    b.push(0);
    control(PDU_DEACTIVATE_ALL, &b)
}

/// Shutdown Denied (the answer to the client's close request when the server keeps going: we
/// let it go instead, so this is not used by default).
pub fn shutdown_denied() -> Vec<u8> {
    data(DATA_SHUTDOWN_DENIED, &[])
}

/// A share control PDU from the client.
#[derive(Debug, PartialEq, Eq)]
pub enum FromClient {
    ConfirmActive(ClientCaps),
    Synchronize,
    Control(u16),
    FontList,
    PersistentKeys,
    Input(Vec<Input>),
    /// Repaint these rectangles (left, top, right, bottom inclusive).
    RefreshRect(Vec<(u16, u16, u16, u16)>),
    /// The client's window is minimized (false) or shown again (true) with its area.
    SuppressOutput(bool),
    Shutdown,
    FrameAck,
    Other(u8),
}

/// Parses a share control PDU sent on the I/O channel.
pub fn from_client(b: &[u8]) -> Res<FromClient> {
    let mut r = Reader::new(b);
    let total = r.u16()? as usize;
    if total == 0x8000 {
        // A flow PDU: nothing to do.
        return Ok(FromClient::Other(0));
    }
    let typ = r.u16()? & 0x0f;
    r.u16()?; // source
    match typ {
        0x3 => confirm_active(&mut r).map(FromClient::ConfirmActive),
        0x7 => {
            r.u32()?; // share id
            r.skip(2)?; // pad, stream id
            r.u16()?; // uncompressed length
            let t2 = r.u8()?;
            let compressed = r.u8()?;
            r.u16()?;
            if compressed & 0x20 != 0 {
                return Err(Bad("compressed share data"));
            }
            Ok(match t2 {
                DATA_SYNCHRONIZE => FromClient::Synchronize,
                DATA_CONTROL => FromClient::Control(r.u16()?),
                DATA_FONT_LIST => FromClient::FontList,
                DATA_PERSISTENT_KEYS => FromClient::PersistentKeys,
                DATA_INPUT => FromClient::Input(crate::input::slow_path(&mut r)?),
                DATA_REFRESH_RECT => {
                    let n = r.u8()? as usize;
                    r.skip(3)?;
                    let mut v = Vec::new();
                    for _ in 0..n.min(64) {
                        v.push((r.u16()?, r.u16()?, r.u16()?, r.u16()?));
                    }
                    FromClient::RefreshRect(v)
                }
                DATA_SUPPRESS_OUTPUT => FromClient::SuppressOutput(r.u8()? != 0),
                DATA_SHUTDOWN_REQUEST => FromClient::Shutdown,
                DATA_FRAME_ACK => FromClient::FrameAck,
                t => FromClient::Other(t),
            })
        }
        _ => Ok(FromClient::Other(0)),
    }
}

fn confirm_active(r: &mut Reader<'_>) -> Res<ClientCaps> {
    r.u32()?; // share id
    r.u16()?; // originator
    let src_len = r.u16()? as usize;
    r.u16()?; // combined length
    r.skip(src_len)?;
    let n = r.u16()?;
    r.u16()?;
    let mut c = ClientCaps::default();
    for _ in 0..n {
        let typ = r.u16()?;
        let len = r.u16()? as usize;
        if len < 4 {
            return Err(Bad("capability length"));
        }
        let body = r.take(len - 4)?;
        let mut b = Reader::new(body);
        match typ {
            1 => {
                b.skip(10)?;
                c.fastpath_output = b.u16().map(|f| f & 0x0001 != 0).unwrap_or(false);
            }
            2 => {
                c.bpp = b.u16()?;
                b.skip(6)?;
                c.width = b.u16()?;
                c.height = b.u16()?;
            }
            8 => {
                b.u16()?;
                c.pointer_cache = b.u16().unwrap_or(0);
            }
            3 => {
                // terminalDescriptor .. orderFlags, then orderSupport[32].
                b.skip(32)?;
                c.scrblt = b.take(32).is_ok_and(|s| s[ORDER_SCRBLT] != 0);
            }
            26 => c.max_request = b.u32().unwrap_or(0),
            27 => c.large_pointer = b.u16().map(|f| f != 0).unwrap_or(false),
            _ => {}
        }
    }
    Ok(c)
}
