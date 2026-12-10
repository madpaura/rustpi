//! # vibe-mmal — the VideoCore's MMAL message protocol
//!
//! A pure library (`no_std` + `alloc`, no syscalls): the messages a host exchanges with the
//! Raspberry Pi firmware's `mmal` VCHIQ service to drive its media components (the H.264
//! decoder `ril.video_decode`, the image processor `ril.isp`...). It builds requests and parses
//! replies; the caller moves them over a VCHIQ service and does the bulk transfers the
//! messages announce.
//!
//! The model: a **component** has a control port, input ports and output ports. A port has a
//! **format** (elementary stream type, encoding, video size/crop/frame rate or audio
//! parameters, extradata) and buffer requirements. Data moves in **buffers**: the host sends
//! one with `BUFFER_FROM_HOST` (input: with its payload, inline up to 128 bytes, else in a bulk
//! transmit that follows; output: empty, to be filled), the firmware returns it with
//! `BUFFER_TO_HOST` (output: the payload inline or in a bulk the host then receives).
//! **Events** (`EVENT_TO_HOST`: format changed, end of stream, error) come on any port.
//!
//! All little-endian; the layouts are the firmware's (MMAL version 15, compatible down to 10).

#![no_std]

extern crate alloc;

#[cfg(test)]
mod tests;

use alloc::vec::Vec;

/// `mmal` as MMAL packs four-character codes (first character in the low byte).
pub const fn fourcc(c: [u8; 4]) -> u32 {
    u32::from_le_bytes(c)
}

pub const MAGIC: u32 = fourcc(*b"mmal");
/// The VCHIQ service (VCHIQ's packing: first character in the high byte) and its versions.
pub const SERVICE: u32 = u32::from_be_bytes(*b"mmal");
pub const VERSION: u16 = 15;
pub const VERSION_MIN: u16 = 10;
/// Largest message, and the header before every payload.
pub const MSG_MAX: usize = 512;
pub const HEADER_SIZE: usize = 24;
/// Payloads up to this size travel inside the buffer message.
pub const SHORT_DATA: usize = 128;
pub const EXTRADATA_MAX: usize = 128;

/// Message types.
pub mod msg {
    pub const GET_VERSION: u32 = 3;
    pub const COMPONENT_CREATE: u32 = 4;
    pub const COMPONENT_DESTROY: u32 = 5;
    pub const COMPONENT_ENABLE: u32 = 6;
    pub const COMPONENT_DISABLE: u32 = 7;
    pub const PORT_INFO_GET: u32 = 8;
    pub const PORT_INFO_SET: u32 = 9;
    pub const PORT_ACTION: u32 = 10;
    pub const BUFFER_FROM_HOST: u32 = 11;
    pub const BUFFER_TO_HOST: u32 = 12;
    pub const PORT_PARAMETER_SET: u32 = 14;
    pub const PORT_PARAMETER_GET: u32 = 15;
    pub const EVENT_TO_HOST: u32 = 16;
}

/// Port types.
pub mod port_type {
    pub const CONTROL: u32 = 1;
    pub const INPUT: u32 = 2;
    pub const OUTPUT: u32 = 3;
    pub const CLOCK: u32 = 4;
}

/// Port actions.
pub mod action {
    pub const ENABLE: u32 = 1;
    pub const DISABLE: u32 = 2;
    pub const FLUSH: u32 = 3;
}

/// Elementary stream types.
pub mod es_type {
    pub const AUDIO: u32 = 2;
    pub const VIDEO: u32 = 3;
}

/// Encodings.
pub mod encoding {
    use super::fourcc;
    pub const H264: u32 = fourcc(*b"H264");
    pub const I420: u32 = fourcc(*b"I420");
    pub const JPEG: u32 = fourcc(*b"JPEG");
    pub const RGBA: u32 = fourcc(*b"RGBA");
    pub const BGRA: u32 = fourcc(*b"BGRA");
    pub const OPAQUE: u32 = fourcc(*b"OPQV");
}

/// Format flags.
pub const FORMAT_FLAG_FRAMED: u32 = 1;

/// Buffer flags.
pub mod flag {
    pub const EOS: u32 = 1 << 0;
    pub const FRAME_START: u32 = 1 << 1;
    pub const FRAME_END: u32 = 1 << 2;
    pub const FRAME: u32 = FRAME_START | FRAME_END;
    pub const KEYFRAME: u32 = 1 << 3;
    pub const DISCONTINUITY: u32 = 1 << 4;
    pub const CONFIG: u32 = 1 << 5;
    pub const CORRUPTED: u32 = 1 << 9;
}

/// Event codes (a buffer's `cmd`).
pub mod event {
    use super::fourcc;
    pub const ERROR: u32 = fourcc(*b"ERRO");
    pub const EOS: u32 = fourcc(*b"EEOS");
    pub const FORMAT_CHANGED: u32 = fourcc(*b"EFCH");
}

/// Parameters (their place in the firmware's enumerations: common group 0, video group 2).
pub mod param {
    pub const SUPPORTED_ENCODINGS: u32 = 0x1;
    pub const ZERO_COPY: u32 = 0x4;
    pub const NO_IMAGE_PADDING: u32 = 0xe;
    pub const VIDEO_DECODE_ERROR_CONCEALMENT: u32 = 0x2_0025;
    pub const VIDEO_INTERLACE_TYPE: u32 = 0x2_002e;
    pub const VIDEO_VALIDATE_TIMESTAMPS: u32 = 0x2_0037;
    pub const VIDEO_STOP_ON_PAR_COLOUR_CHANGE: u32 = 0x2_0038;
}

/// "Time unknown" for buffer timestamps.
pub const TIME_UNKNOWN: i64 = i64::MIN;

/// Why a message could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Shorter than its layout.
    Short,
    /// Not an MMAL message.
    BadMagic,
    /// A reply of another type than asked for.
    Unexpected(u32),
    /// The firmware's status (`ENOMEM` 1, `ENOSPC` 2, `EINVAL` 3, `ENOSYS` 4...).
    Status(u32),
}

fn put(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn put64(v: &mut Vec<u8>, x: i64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn get(b: &[u8], at: usize) -> Result<u32, Error> {
    b.get(at..at + 4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .ok_or(Error::Short)
}

fn get64(b: &[u8], at: usize) -> Result<i64, Error> {
    let lo = get(b, at)? as u64;
    let hi = get(b, at + 4)? as u64;
    Ok((hi << 32 | lo) as i64)
}

/// A message: header (magic, type, control service 0, context, status 0, padding) + payload.
fn message(kind: u32, context: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_SIZE + payload.len());
    for w in [MAGIC, kind, 0, context, 0, 0] {
        put(&mut v, w);
    }
    v.extend_from_slice(payload);
    v
}

/// A received message's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: u32,
    pub context: u32,
    pub status: u32,
}

/// The header of `m` and its payload.
pub fn parse(m: &[u8]) -> Result<(Header, &[u8]), Error> {
    if get(m, 0)? != MAGIC {
        return Err(Error::BadMagic);
    }
    Ok((
        Header {
            kind: get(m, 4)?,
            context: get(m, 12)?,
            status: get(m, 16)?,
        },
        &m[HEADER_SIZE..],
    ))
}

/// The payload of a reply of type `kind` whose first word is a status, checked.
fn reply(m: &[u8], kind: u32) -> Result<&[u8], Error> {
    let (h, p) = parse(m)?;
    if h.kind != kind {
        return Err(Error::Unexpected(h.kind));
    }
    match get(p, 0)? {
        0 => Ok(p),
        s => Err(Error::Status(s)),
    }
}

/// A rational (frame rate, pixel aspect ratio).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fract {
    pub num: i32,
    pub den: i32,
}

/// A rectangle (crop).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The type-specific part of a format (video; audio shares the space).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub crop: Rect,
    pub frame_rate: Fract,
    pub par: Fract,
    pub color_space: u32,
}

/// The audio view of the same 44 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Audio {
    pub channels: u32,
    pub sample_rate: u32,
    pub bits_per_sample: u32,
    pub block_align: u32,
}

/// An elementary stream format.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Format {
    pub es_type: u32,
    pub encoding: u32,
    pub encoding_variant: u32,
    pub bitrate: u32,
    pub flags: u32,
    pub video: Video,
    pub extradata: Vec<u8>,
}

impl Format {
    pub fn audio(&self) -> Audio {
        Audio {
            channels: self.video.width,
            sample_rate: self.video.height,
            bits_per_sample: self.video.crop.x as u32,
            block_align: self.video.crop.y as u32,
        }
    }

    pub fn set_audio(&mut self, a: Audio) {
        self.video = Video {
            width: a.channels,
            height: a.sample_rate,
            crop: Rect {
                x: a.bits_per_sample as i32,
                y: a.block_align as i32,
                ..Rect::default()
            },
            ..Video::default()
        };
    }

    /// Format (32 bytes), type-specific part (44), extradata (128): 204 bytes.
    fn encode(&self, v: &mut Vec<u8>) {
        for w in [
            self.es_type,
            self.encoding,
            self.encoding_variant,
            0,
            self.bitrate,
            self.flags,
            self.extradata.len().min(EXTRADATA_MAX) as u32,
            0,
        ] {
            put(v, w);
        }
        let s = &self.video;
        for w in [
            s.width,
            s.height,
            s.crop.x as u32,
            s.crop.y as u32,
            s.crop.width as u32,
            s.crop.height as u32,
            s.frame_rate.num as u32,
            s.frame_rate.den as u32,
            s.par.num as u32,
            s.par.den as u32,
            s.color_space,
        ] {
            put(v, w);
        }
        let mut extra = [0u8; EXTRADATA_MAX];
        let n = self.extradata.len().min(EXTRADATA_MAX);
        extra[..n].copy_from_slice(&self.extradata[..n]);
        v.extend_from_slice(&extra);
    }

    fn decode(b: &[u8]) -> Result<Format, Error> {
        let w = |i: usize| get(b, 4 * i);
        let extra_len = (w(6)? as usize).min(EXTRADATA_MAX);
        let s = |i: usize| get(b, 32 + 4 * i);
        let extradata = b.get(76..76 + extra_len).ok_or(Error::Short)?.to_vec();
        Ok(Format {
            es_type: w(0)?,
            encoding: w(1)?,
            encoding_variant: w(2)?,
            bitrate: w(4)?,
            flags: w(5)?,
            video: Video {
                width: s(0)?,
                height: s(1)?,
                crop: Rect {
                    x: s(2)? as i32,
                    y: s(3)? as i32,
                    width: s(4)? as i32,
                    height: s(5)? as i32,
                },
                frame_rate: Fract {
                    num: s(6)? as i32,
                    den: s(7)? as i32,
                },
                par: Fract {
                    num: s(8)? as i32,
                    den: s(9)? as i32,
                },
                color_space: s(10)?,
            },
            extradata,
        })
    }
}

/// A port as the firmware describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Port {
    pub handle: u32,
    pub port_type: u32,
    pub index: u32,
    pub enabled: bool,
    pub buffer_num_min: u32,
    pub buffer_size_min: u32,
    pub buffer_alignment_min: u32,
    pub buffer_num_recommended: u32,
    pub buffer_size_recommended: u32,
    /// What the host asks for (set before enabling).
    pub buffer_num: u32,
    pub buffer_size: u32,
    pub capabilities: u32,
    pub format: Format,
}

impl Port {
    /// The 64-byte port record.
    fn encode(&self, v: &mut Vec<u8>) {
        for w in [0, 0, self.port_type] {
            put(v, w);
        }
        v.extend_from_slice(&(self.index as u16).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        for w in [
            self.enabled as u32,
            0,
            self.buffer_num_min,
            self.buffer_size_min,
            self.buffer_alignment_min,
            self.buffer_num_recommended,
            self.buffer_size_recommended,
            self.buffer_num,
            self.buffer_size,
            0,
            0,
            self.capabilities,
        ] {
            put(v, w);
        }
    }
}

/// `GET_VERSION`.
pub fn get_version(context: u32) -> Vec<u8> {
    message(msg::GET_VERSION, context, &[0; 16])
}

/// `(major, minor)` from a `GET_VERSION` reply.
pub fn version_reply(m: &[u8]) -> Result<(u32, u32), Error> {
    let (h, p) = parse(m)?;
    if h.kind != msg::GET_VERSION {
        return Err(Error::Unexpected(h.kind));
    }
    Ok((get(p, 4)?, get(p, 8)?))
}

/// `COMPONENT_CREATE` of `name` (`ril.video_decode`...); `client_component` comes back in
/// its events.
pub fn component_create(context: u32, client_component: u32, name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    put(&mut p, client_component);
    let mut n = [0u8; 128];
    let len = name.len().min(127);
    n[..len].copy_from_slice(&name.as_bytes()[..len]);
    p.extend_from_slice(&n);
    put(&mut p, 0);
    message(msg::COMPONENT_CREATE, context, &p)
}

/// A created component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component {
    pub handle: u32,
    pub inputs: u32,
    pub outputs: u32,
    pub clocks: u32,
}

pub fn component_create_reply(m: &[u8]) -> Result<Component, Error> {
    let p = reply(m, msg::COMPONENT_CREATE)?;
    Ok(Component {
        handle: get(p, 4)?,
        inputs: get(p, 8)?,
        outputs: get(p, 12)?,
        clocks: get(p, 16)?,
    })
}

/// `COMPONENT_ENABLE`/`DISABLE`/`DESTROY` (`kind`: [`msg`]).
pub fn component_op(kind: u32, context: u32, component: u32) -> Vec<u8> {
    message(kind, context, &component.to_le_bytes())
}

/// The status of a reply whose payload starts with one (`kind` checked).
pub fn status_reply(m: &[u8], kind: u32) -> Result<(), Error> {
    reply(m, kind).map(|_| ())
}

/// `PORT_INFO_GET`.
pub fn port_info_get(context: u32, component: u32, port_type: u32, index: u32) -> Vec<u8> {
    let mut p = Vec::new();
    for w in [component, port_type, index] {
        put(&mut p, w);
    }
    message(msg::PORT_INFO_GET, context, &p)
}

/// A port from a `PORT_INFO_GET` (or `PORT_INFO_SET`) reply.
pub fn port_info_reply(m: &[u8], kind: u32) -> Result<Port, Error> {
    let p = reply(m, kind)?;
    // status, component, port type, index, found, port handle; port record (64).
    let r = 24;
    let pw = |i: usize| get(p, r + 16 + 4 * i);
    Ok(Port {
        handle: get(p, 20)?,
        port_type: get(p, 8)?,
        index: get(p, 12)?,
        enabled: get(p, r + 16)? != 0,
        buffer_num_min: pw(2)?,
        buffer_size_min: pw(3)?,
        buffer_alignment_min: pw(4)?,
        buffer_num_recommended: pw(5)?,
        buffer_size_recommended: pw(6)?,
        buffer_num: pw(7)?,
        buffer_size: pw(8)?,
        capabilities: pw(11)?,
        format: Format::decode(p.get(r + 64..).ok_or(Error::Short)?)?,
    })
}

/// `PORT_INFO_SET`: commits `port`'s format and buffer numbers.
pub fn port_info_set(context: u32, component: u32, port: &Port) -> Vec<u8> {
    let mut p = Vec::new();
    for w in [component, port.port_type, port.index] {
        put(&mut p, w);
    }
    port.encode(&mut p);
    port.format.encode(&mut p);
    message(msg::PORT_INFO_SET, context, &p)
}

/// `PORT_ACTION` on a port (enable, disable, flush).
pub fn port_action(context: u32, component: u32, port: &Port, what: u32) -> Vec<u8> {
    let mut p = Vec::new();
    for w in [component, port.handle, what] {
        put(&mut p, w);
    }
    port.encode(&mut p);
    message(msg::PORT_ACTION, context, &p)
}

/// `PORT_PARAMETER_SET` of `id` to `value` (at most 384 bytes).
pub fn parameter_set(context: u32, component: u32, port: u32, id: u32, value: &[u8]) -> Vec<u8> {
    let n = value.len().min(384);
    let mut p = Vec::new();
    for w in [component, port, id, (8 + n) as u32] {
        put(&mut p, w);
    }
    p.extend_from_slice(&value[..n]);
    message(msg::PORT_PARAMETER_SET, context, &p)
}

/// A buffer going to the firmware (`BUFFER_FROM_HOST`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BufferFromHost {
    pub component: u32,
    pub port: u32,
    /// Comes back in `BUFFER_TO_HOST`: which buffer this is.
    pub client_context: u32,
    /// Echoed back too (a host value; not a firmware address without zero copy).
    pub data: u32,
    pub alloc_size: u32,
    /// Payload bytes (input), 0 for an empty output buffer.
    pub length: u32,
    pub flags: u32,
    pub pts: i64,
    pub dts: i64,
    /// A payload of at most [`SHORT_DATA`] bytes travels in the message; a longer one in a
    /// bulk transmit sent right after.
    pub short_data: Option<Vec<u8>>,
}

pub fn buffer_from_host(context: u32, b: &BufferFromHost) -> Vec<u8> {
    let mut p = Vec::with_capacity(268);
    // The driver buffer, its reference copy.
    for w in [MAGIC, b.component, b.port, b.client_context, 0, 0, 0, 0] {
        put(&mut p, w);
    }
    // Header: next, priv, cmd, data, alloc size, length, offset, flags, pts, dts, type, user.
    for w in [0, 0, 0, b.data, b.alloc_size, b.length, 0, b.flags] {
        put(&mut p, w);
    }
    put64(&mut p, b.pts);
    put64(&mut p, b.dts);
    put(&mut p, 0);
    put(&mut p, 0);
    // Type-specific (video planes): unused.
    p.resize(p.len() + 40, 0);
    // Zero copy, reference, payload in message, short data.
    put(&mut p, 0);
    put(&mut p, 0);
    let mut short = [0u8; SHORT_DATA];
    let inline = b.short_data.as_ref().map_or(0, |d| d.len().min(SHORT_DATA));
    if let Some(d) = &b.short_data {
        short[..inline].copy_from_slice(&d[..inline]);
    }
    put(&mut p, inline as u32);
    p.extend_from_slice(&short);
    message(msg::BUFFER_FROM_HOST, context, &p)
}

/// A buffer coming back (`BUFFER_TO_HOST`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferToHost {
    /// The message status (non-zero: the buffer carries no data).
    pub status: u32,
    pub component: u32,
    pub port: u32,
    pub client_context: u32,
    pub cmd: u32,
    pub data: u32,
    pub length: u32,
    pub offset: u32,
    pub flags: u32,
    pub pts: i64,
    pub dts: i64,
    /// The payload when it came in the message; else (`length > 0`) receive it in a bulk.
    pub inline: Option<Vec<u8>>,
    /// A zero-copy buffer: the payload is already in the shared memory, no bulk follows.
    pub zero_copy: bool,
}

pub fn buffer_to_host(m: &[u8]) -> Result<BufferToHost, Error> {
    let (h, p) = parse(m)?;
    if h.kind != msg::BUFFER_TO_HOST {
        return Err(Error::Unexpected(h.kind));
    }
    if get(p, 0)? != MAGIC {
        return Err(Error::BadMagic);
    }
    // Driver buffer and its reference (32), buffer header (56), type-specific (40), zero copy,
    // reference, payload in message, short data.
    let hdr = 32;
    let in_msg = get(p, 136)? as usize;
    let inline = (in_msg > 0).then(|| p.get(140..140 + in_msg.min(SHORT_DATA)).map(|d| d.to_vec()));
    Ok(BufferToHost {
        status: h.status,
        component: get(p, 4)?,
        port: get(p, 8)?,
        client_context: get(p, 12)?,
        cmd: get(p, hdr + 8)?,
        data: get(p, hdr + 12)?,
        length: get(p, hdr + 20)?,
        offset: get(p, hdr + 24)?,
        flags: get(p, hdr + 28)?,
        pts: get64(p, hdr + 32)?,
        dts: get64(p, hdr + 40)?,
        inline: inline.flatten(),
        zero_copy: get(p, 128)? != 0,
    })
}

/// An event (`EVENT_TO_HOST`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub client_component: u32,
    pub port_type: u32,
    pub port_num: u32,
    /// [`event`] code.
    pub cmd: u32,
    /// The event's data (format changed: a [`FormatChanged`]), when it fit the message.
    pub data: Vec<u8>,
}

pub fn event_to_host(m: &[u8]) -> Result<Event, Error> {
    let (h, p) = parse(m)?;
    if h.kind != msg::EVENT_TO_HOST {
        return Err(Error::Unexpected(h.kind));
    }
    let len = (get(p, 16)? as usize).min(256);
    Ok(Event {
        client_component: get(p, 0)?,
        port_type: get(p, 4)?,
        port_num: get(p, 8)?,
        cmd: get(p, 12)?,
        data: p.get(20..20 + len).ok_or(Error::Short)?.to_vec(),
    })
}

/// The data of a format-changed event: the new buffer requirements and format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatChanged {
    pub buffer_size_min: u32,
    pub buffer_num_min: u32,
    pub buffer_size_recommended: u32,
    pub buffer_num_recommended: u32,
    pub format: Format,
}

pub fn format_changed(data: &[u8]) -> Result<FormatChanged, Error> {
    Ok(FormatChanged {
        buffer_size_min: get(data, 0)?,
        buffer_num_min: get(data, 4)?,
        buffer_size_recommended: get(data, 8)?,
        buffer_num_recommended: get(data, 12)?,
        format: Format::decode(data.get(20..).ok_or(Error::Short)?)?,
    })
}
