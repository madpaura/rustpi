//! The VideoCore's codecs through MMAL, for any program holding a resource with
//! `rights::MEDIA`: the encoders (`ril.video_encode`: H.264, `ril.image_encode`: JPEG; raw I420
//! in, the compressed stream out) and the JPEG decoder (`ril.image_decode`, [`decode_jpeg`]),
//! all through VMOs and VCHIQ bulk transfers. The plumbing (buffers, replies, the output port's
//! format changes, the component's teardown) is the Video app's decoder's
//! (`user/video/src/decoder.rs`, which keeps its own for its zero-copy path); only the setups
//! differ.

// The decoder's zero-copy path and picture timing come along unused.
#![allow(dead_code)]

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use vibe_mmal as mmal;
use vibe_mmal::{BufferFromHost, Port};
use crate::time::{Duration, Instant};
use crate::vc::Service;
use crate::vmo::{self, Mapping, Vmo};
use crate::{Error, Handle};

const INPUT_COUNT: usize = 4;
/// Pictures queued at the decoder.
const OUTPUT_COUNT: usize = 4;
const REPLY_WAIT: Duration = Duration::from_secs(2);
const TEARDOWN_WAIT: Duration = Duration::from_millis(500);

/// Why decoding stopped (read through `Debug` in log lines).
#[derive(Debug)]
#[allow(dead_code)]
pub enum CodecError {
    Os(Error),
    Mmal(mmal::Error),
    /// The firmware said something else than expected.
    Protocol(&'static str),
}

impl From<Error> for CodecError {
    fn from(e: Error) -> Self {
        CodecError::Os(e)
    }
}

impl From<mmal::Error> for CodecError {
    fn from(e: mmal::Error) -> Self {
        CodecError::Mmal(e)
    }
}

type R<T> = Result<T, CodecError>;

enum Mem {
    /// Our memory: data moves by bulk transfers.
    Own { vmo: Vmo, map: Mapping },
    /// Memory the firmware has (its handle): the decoder writes into it directly.
    Shared { vc_handle: u32 },
}

struct Buffer {
    mem: Mem,
    size: usize,
    /// With the decoder now.
    busy: bool,
}

impl Buffer {
    fn new(size: usize) -> R<Buffer> {
        let size = size.next_multiple_of(4096);
        let vmo = Vmo::create(size)?;
        let map = vmo.map(0, size, vmo::READ | vmo::WRITE)?;
        Ok(Buffer {
            mem: Mem::Own { vmo, map },
            size,
            busy: false,
        })
    }

    fn shared(vc_handle: u32, size: usize) -> Buffer {
        Buffer {
            mem: Mem::Shared { vc_handle },
            size,
            busy: false,
        }
    }

    fn vmo(&self) -> Option<&Vmo> {
        match &self.mem {
            Mem::Own { vmo, .. } => Some(vmo),
            Mem::Shared { .. } => None,
        }
    }

    fn map(&self) -> Option<&Mapping> {
        match &self.mem {
            Mem::Own { map, .. } => Some(map),
            Mem::Shared { .. } => None,
        }
    }
}

/// The size of an I420 output buffer for a `width x height` stream (the decoder's alignment).
pub fn output_size(width: u32, height: u32) -> usize {
    (width.next_multiple_of(32) * height.next_multiple_of(16) * 3 / 2) as usize
}

/// A decoded picture: I420 (Y, then U and V at half size) in buffer `index`.
#[derive(Clone, Copy, Debug)]
pub struct Picture {
    pub index: usize,
    pub length: usize,
    /// Presentation time (microseconds, as given with the input).
    pub pts: i64,
    /// MMAL buffer flags (end of stream, corrupted...).
    #[allow(dead_code)]
    pub flags: u32,
}

/// The output layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Luma stride and rows (aligned), and the visible size.
    pub stride: u32,
    pub rows: u32,
    pub width: u32,
    pub height: u32,
}

pub struct Codec {
    svc: Service,
    context: u32,
    component: u32,
    input: Port,
    output: Port,
    inputs: Vec<Buffer>,
    outputs: Vec<Buffer>,
    pub layout: Layout,
    /// Messages that arrived while waiting for a reply.
    backlog: VecDeque<Vec<u8>>,
    ready: VecDeque<Picture>,
    /// The output port takes buffers (not while it is being reconfigured).
    output_on: bool,
    pub eos: bool,
    /// Time spent in bulk receives (microseconds), for statistics.
    pub bulk_us: u64,
    /// Output buffers are the caller's shared memory.
    shared: bool,
    /// How long a request waits for its reply (short while tearing down).
    reply_wait: Duration,
}

/// The firmware keeps a component (and the GPU memory of its pictures) after the service
/// closes: disable and destroy it explicitly, as Linux's MMAL client does, or the memory is
/// lost until a reboot and the next decoder cannot start.
impl Drop for Codec {
    fn drop(&mut self) {
        if self.component == 0 {
            return;
        }
        self.reply_wait = TEARDOWN_WAIT;
        self.output_on = false;
        let _ = self.port_action(mmal::port_type::OUTPUT, mmal::action::DISABLE);
        let _ = self.port_action(mmal::port_type::INPUT, mmal::action::DISABLE);
        for op in [mmal::msg::COMPONENT_DISABLE, mmal::msg::COMPONENT_DESTROY] {
            let ctx = self.next();
            let _ = self.call(mmal::component_op(op, ctx, self.component));
        }
    }
}

impl Codec {
    /// Opens MMAL with `resource` (it needs `rights::MEDIA`) and sets up a decoder for H.264 of
    /// `width x height` (the coded size), `fps` frames per second (0: unknown). `shared`: the
    /// firmware handles of zero-copy output buffers of [`output_size`] bytes (buffer `i` of
    /// pictures is `shared[i]`), none given to the decoder yet; else buffers of its own.
    /// Opens MMAL with `resource` (it needs `rights::MEDIA`) and sets up `ril.image_decode`:
    /// a JPEG file in (in buffers of up to `input_size` bytes), I420 out at the picture's own
    /// size, which the decoder announces (a format change) before the picture.
    pub fn new_jpeg_decoder(resource: &Handle, input_size: usize) -> R<Codec> {
        let svc = Service::open(resource, mmal::SERVICE, mmal::VERSION, mmal::VERSION_MIN)?;
        let mut d = Codec {
            svc,
            context: 1,
            component: 0,
            input: Port::default(),
            output: Port::default(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            layout: Layout { stride: 0, rows: 0, width: 0, height: 0 },
            backlog: VecDeque::new(),
            ready: VecDeque::new(),
            output_on: false,
            bulk_us: 0,
            eos: false,
            shared: false,
            reply_wait: REPLY_WAIT,
        };
        let ctx = d.next();
        let c = mmal::component_create_reply(&d.call(mmal::component_create(ctx, 0, "ril.image_decode"))?)?;
        if c.inputs < 1 || c.outputs < 1 {
            return Err(CodecError::Protocol("decoder without ports"));
        }
        d.component = c.handle;
        let mut p = d.port_get(mmal::port_type::INPUT)?;
        p.format.es_type = mmal::es_type::VIDEO;
        p.format.encoding = mmal::encoding::JPEG;
        p.buffer_num = (INPUT_COUNT as u32).max(p.buffer_num_min);
        p.buffer_size = (input_size as u32).max(p.buffer_size_min).max(p.buffer_size_recommended);
        d.port_set(&p)?;
        d.input = d.port_get(mmal::port_type::INPUT)?;
        let mut o = d.port_get(mmal::port_type::OUTPUT)?;
        o.format.es_type = mmal::es_type::VIDEO;
        o.format.encoding = mmal::encoding::I420;
        d.port_set(&o)?;
        let mut o = d.port_get(mmal::port_type::OUTPUT)?;
        o.buffer_num = (OUTPUT_COUNT as u32).max(o.buffer_num_min);
        o.buffer_size = o.buffer_size_recommended.max(o.buffer_size_min);
        d.port_set(&o)?;
        d.output = d.port_get(mmal::port_type::OUTPUT)?;
        d.set_layout();
        for _ in 0..d.input.buffer_num {
            d.inputs.push(Buffer::new(d.input.buffer_size as usize)?);
        }
        for _ in 0..d.output.buffer_num {
            d.outputs.push(Buffer::new(d.output.buffer_size.max(4096) as usize)?);
        }
        d.port_action(mmal::port_type::INPUT, mmal::action::ENABLE)?;
        d.port_action(mmal::port_type::OUTPUT, mmal::action::ENABLE)?;
        let ctx = d.next();
        mmal::status_reply(&d.call(mmal::component_op(mmal::msg::COMPONENT_ENABLE, ctx, d.component))?, mmal::msg::COMPONENT_ENABLE)?;
        d.output_on = true;
        for i in 0..d.outputs.len() {
            d.give_output(i)?;
        }
        Ok(d)
    }

    /// The input buffers' size (how much of a file one `send` takes).
    pub fn input_size(&self) -> usize {
        self.input.buffer_size as usize
    }

    /// Opens MMAL with `resource` (it needs `rights::MEDIA`) and sets up `component` for I420
    /// input of `width x height` at `fps`, giving `out_encoding` (H.264 at `bitrate` bits per
    /// second, or JPEG).
    pub fn new(resource: &Handle, component: &str, out_encoding: u32, width: u32, height: u32, fps: u32, bitrate: u32) -> R<Codec> {
        let svc = Service::open(resource, mmal::SERVICE, mmal::VERSION, mmal::VERSION_MIN)?;
        let mut d = Codec {
            svc,
            context: 1,
            component: 0,
            input: Port::default(),
            output: Port::default(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            layout: Layout { stride: 0, rows: 0, width, height },
            backlog: VecDeque::new(),
            ready: VecDeque::new(),
            output_on: false,
            bulk_us: 0,
            eos: false,
            shared: false,
            reply_wait: REPLY_WAIT,
        };
        let ctx = d.next();
        let c = mmal::component_create_reply(&d.call(mmal::component_create(ctx, 0, component))?)?;
        if c.inputs < 1 || c.outputs < 1 {
            return Err(CodecError::Protocol("encoder without ports"));
        }
        d.component = c.handle;
        let crop = mmal::Rect { x: 0, y: 0, width: width as i32, height: height as i32 };
        // Output first: the encoders size their input from it.
        let mut o = d.port_get(mmal::port_type::OUTPUT)?;
        o.format.es_type = mmal::es_type::VIDEO;
        o.format.encoding = out_encoding;
        o.format.bitrate = bitrate;
        o.format.video.width = width.next_multiple_of(32);
        o.format.video.height = height.next_multiple_of(16);
        o.format.video.crop = crop;
        o.format.video.frame_rate = mmal::Fract { num: fps.max(1) as i32, den: 1 };
        d.port_set(&o)?;
        // Input: I420 at the picture's size.
        let mut p = d.port_get(mmal::port_type::INPUT)?;
        p.format.es_type = mmal::es_type::VIDEO;
        p.format.encoding = mmal::encoding::I420;
        p.format.video.width = width.next_multiple_of(32);
        p.format.video.height = height.next_multiple_of(16);
        p.format.video.crop = crop;
        p.format.video.frame_rate = mmal::Fract { num: fps.max(1) as i32, den: 1 };
        p.buffer_num = (INPUT_COUNT as u32).max(p.buffer_num_min);
        p.buffer_size = (output_size(width, height) as u32).max(p.buffer_size_min);
        d.port_set(&p)?;
        d.input = d.port_get(mmal::port_type::INPUT)?;
        let mut o = d.port_get(mmal::port_type::OUTPUT)?;
        o.buffer_num = (OUTPUT_COUNT as u32).max(o.buffer_num_min);
        o.buffer_size = o.buffer_size_recommended.max(o.buffer_size_min).max(256 << 10);
        d.port_set(&o)?;
        d.output = d.port_get(mmal::port_type::OUTPUT)?;
        d.set_layout();
        for _ in 0..d.input.buffer_num {
            d.inputs.push(Buffer::new(d.input.buffer_size as usize)?);
        }
        for _ in 0..d.output.buffer_num {
            d.outputs.push(Buffer::new(d.output.buffer_size as usize)?);
        }
        d.port_action(mmal::port_type::INPUT, mmal::action::ENABLE)?;
        d.port_action(mmal::port_type::OUTPUT, mmal::action::ENABLE)?;
        let ctx = d.next();
        mmal::status_reply(&d.call(mmal::component_op(mmal::msg::COMPONENT_ENABLE, ctx, d.component))?, mmal::msg::COMPONENT_ENABLE)?;
        d.output_on = true;
        for i in 0..d.outputs.len() {
            d.give_output(i)?;
        }
        crate::println!(
            "vcodec: {} up: input {} x {} bytes, output {} x {} bytes ({}x{})",
            component,
            d.input.buffer_num,
            d.input.buffer_size,
            d.output.buffer_num,
            d.output.buffer_size,
            d.input.format.video.width,
            d.input.format.video.height
        );
        Ok(d)
    }

    fn next(&mut self) -> u32 {
        self.context = self.context.wrapping_add(1).max(1);
        self.context
    }

    fn set_layout(&mut self) {
        let v = &self.output.format.video;
        self.layout.stride = v.width;
        self.layout.rows = v.height;
        if v.crop.width > 0 && v.crop.height > 0 {
            self.layout.width = v.crop.width as u32;
            self.layout.height = v.crop.height as u32;
        }
    }

    /// Sends a request and waits for the reply with its context; other messages wait in the
    /// backlog.
    fn call(&mut self, m: Vec<u8>) -> R<Vec<u8>> {
        let (h, _) = mmal::parse(&m)?;
        self.svc.send(&m)?;
        let deadline = Instant::now() + self.reply_wait;
        loop {
            let r = match self.svc.recv(Some(deadline)) {
                Ok(r) => r,
                Err(e) => {
                    crate::println!(
                        "vcodec: no reply to message type {} (context {}): {:?}; {} others waiting",
                        h.kind,
                        h.context,
                        e,
                        self.backlog.len()
                    );
                    for b in &self.backlog {
                        if let Ok((bh, _)) = mmal::parse(b) {
                            crate::println!(
                                "vcodec:   waiting: type {} context {} status {}",
                                bh.kind,
                                bh.context,
                                bh.status
                            );
                        }
                    }
                    return Err(e.into());
                }
            };
            match mmal::parse(&r) {
                Ok((rh, _)) if rh.kind == h.kind && rh.context == h.context => return Ok(r),
                // A returned buffer may come with a bulk transfer the firmware waits on before
                // it answers anything else: take it now.
                Ok((rh, _)) if rh.kind == mmal::msg::BUFFER_TO_HOST => self.handle(&r)?,
                _ => self.backlog.push_back(r),
            }
        }
    }

    fn port_get(&mut self, ty: u32) -> R<Port> {
        let ctx = self.next();
        let m = mmal::port_info_get(ctx, self.component, ty, 0);
        Ok(mmal::port_info_reply(
            &self.call(m)?,
            mmal::msg::PORT_INFO_GET,
        )?)
    }

    fn port_set(&mut self, p: &Port) -> R<()> {
        let ctx = self.next();
        let m = mmal::port_info_set(ctx, self.component, p);
        mmal::status_reply(&self.call(m)?, mmal::msg::PORT_INFO_SET)?;
        Ok(())
    }

    fn port_action(&mut self, ty: u32, what: u32) -> R<()> {
        let p = if ty == mmal::port_type::INPUT {
            self.input.clone()
        } else {
            self.output.clone()
        };
        let ctx = self.next();
        let m = mmal::port_action(ctx, self.component, &p, what);
        mmal::status_reply(&self.call(m)?, mmal::msg::PORT_ACTION)?;
        Ok(())
    }

    /// Gives output buffer `i` to the decoder, empty.
    fn give_output(&mut self, i: usize) -> R<()> {
        if !self.output_on {
            return Ok(());
        }
        let b = &mut self.outputs[i];
        b.busy = true;
        let data = match b.mem {
            Mem::Shared { vc_handle } => vc_handle,
            Mem::Own { .. } => 0x1000 + i as u32,
        };
        let msg = BufferFromHost {
            component: self.component,
            port: self.output.handle,
            client_context: 0x1000 + i as u32,
            data,
            alloc_size: b.size as u32,
            length: 0,
            flags: 0,
            pts: mmal::TIME_UNKNOWN,
            dts: mmal::TIME_UNKNOWN,
            short_data: None,
        };
        let ctx = self.next();
        self.svc.send(&mmal::buffer_from_host(ctx, &msg))?;
        Ok(())
    }

    /// An input buffer is free.
    pub fn can_send(&self) -> bool {
        self.inputs.iter().any(|b| !b.busy)
    }

    /// Sends one access unit (Annex B, `fill` writes it into the buffer and returns its
    /// length), with its presentation time in microseconds. `false`: no free input buffer.
    pub fn send(&mut self, pts: i64, flags: u32, fill: impl FnOnce(&mut [u8]) -> usize) -> R<bool> {
        let Some(i) = self.inputs.iter().position(|b| !b.busy) else {
            return Ok(false);
        };
        let size = self.inputs[i].size;
        let Some(map) = self.inputs[i].map() else {
            return Ok(false);
        };
        // SAFETY: the mapping is ours and the decoder does not hold this buffer (`busy` false).
        let buf = unsafe { map.as_mut_slice() };
        let len = fill(buf).min(size);
        let short = len <= mmal::SHORT_DATA;
        let short_data = short.then(|| buf[..len].to_vec());
        self.inputs[i].busy = true;
        let msg = BufferFromHost {
            component: self.component,
            port: self.input.handle,
            client_context: 1 + i as u32,
            data: 1 + i as u32,
            alloc_size: size as u32,
            length: len as u32,
            flags: flags | mmal::flag::FRAME_END,
            pts,
            dts: mmal::TIME_UNKNOWN,
            short_data,
        };
        let ctx = self.next();
        self.svc.send(&mmal::buffer_from_host(ctx, &msg))?;
        if !short
            && len > 0
            && let Some(vmo) = self.inputs[i].vmo()
        {
            let n = len.next_multiple_of(4).min(size);
            self.svc.bulk_transmit(vmo, 0, n)?;
        }
        Ok(true)
    }

    /// Tells the decoder the stream ended (it then returns every picture it holds).
    pub fn end(&mut self) -> R<()> {
        self.send(mmal::TIME_UNKNOWN, mmal::flag::EOS, |_| 0)
            .map(|_| ())
    }

    /// Handles what the decoder sent, waiting up to `timeout` for the first message; returns
    /// the next decoded picture, if any.
    pub fn poll(&mut self, timeout: Duration) -> R<Option<Picture>> {
        if let Some(p) = self.ready.pop_front() {
            return Ok(Some(p));
        }
        let mut first = true;
        loop {
            let m = match self.backlog.pop_front() {
                Some(m) => m,
                None => {
                    let deadline = if first {
                        Some(Instant::now() + timeout)
                    } else {
                        Some(Instant::now())
                    };
                    match self.svc.recv(deadline) {
                        Ok(m) => m,
                        Err(Error::TIMED_OUT) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            };
            first = false;
            self.handle(&m)?;
            if !self.ready.is_empty() {
                break;
            }
        }
        Ok(self.ready.pop_front())
    }

    fn handle(&mut self, m: &[u8]) -> R<()> {
        let (h, _) = mmal::parse(m)?;
        match h.kind {
            mmal::msg::BUFFER_TO_HOST => {
                let b = mmal::buffer_to_host(m)?;
                if b.port == self.input.handle {
                    if let Some(x) = (b.client_context as usize)
                        .checked_sub(1)
                        .and_then(|i| self.inputs.get_mut(i))
                    {
                        x.busy = false;
                    }
                    return Ok(());
                }
                let Some(i) = (b.client_context as usize).checked_sub(0x1000) else {
                    return Ok(());
                };
                if i >= self.outputs.len() {
                    return Ok(());
                }
                if b.flags & mmal::flag::EOS != 0 {
                    self.eos = true;
                }
                let mut len = b.length as usize;
                if len > 0 && !b.zero_copy && !self.shared {
                    let out = &self.outputs[i];
                    if let (Some(data), Some(map)) = (&b.inline, out.map()) {
                        // SAFETY: our buffer, back from the decoder.
                        let dst = unsafe { map.as_mut_slice() };
                        dst[..data.len()].copy_from_slice(data);
                        len = data.len();
                    } else if let Some(vmo) = out.vmo() {
                        let want = len.next_multiple_of(4).min(out.size);
                        let t = Instant::now();
                        len = self.svc.bulk_receive(vmo, 0, want)?.min(len);
                        self.bulk_us += t.elapsed().as_micros() as u64;
                    }
                }
                self.outputs[i].busy = false;
                if len > 0 && b.status == 0 && b.cmd == 0 {
                    self.ready.push_back(Picture {
                        index: i,
                        length: len,
                        pts: b.pts,
                        flags: b.flags,
                    });
                } else if self.output_on {
                    // Nothing to show: straight back.
                    self.give_output(i)?;
                }
            }
            mmal::msg::EVENT_TO_HOST => {
                let e = mmal::event_to_host(m)?;
                if e.cmd == mmal::event::FORMAT_CHANGED {
                    let c = mmal::format_changed(&e.data)?;
                    crate::println!(
                        "vcodec: decoder format {}x{} (visible {}x{}), {} buffers of {} bytes",
                        c.format.video.width,
                        c.format.video.height,
                        c.format.video.crop.width,
                        c.format.video.crop.height,
                        c.buffer_num_recommended,
                        c.buffer_size_recommended
                    );
                    self.reformat(c)?;
                } else if e.cmd == mmal::event::EOS {
                    self.eos = true;
                } else if e.cmd == mmal::event::ERROR {
                    return Err(CodecError::Protocol("decoder error event"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The output format changed: disable the output port, take the new format and buffer
    /// sizes, enable it again with fresh buffers.
    fn reformat(&mut self, c: mmal::FormatChanged) -> R<()> {
        // The format we set already (the usual case: the event confirms the stream's size):
        // nothing to do, and no picture is lost to a port restart.
        let cur = &self.output.format;
        let same = c.format.encoding == cur.encoding
            && c.format.video.width == cur.video.width
            && c.format.video.height == cur.video.height
            && c.format.video.crop == cur.video.crop
            && c.buffer_size_min <= self.output.buffer_size
            && c.buffer_num_min <= self.output.buffer_num;
        if same {
            return Ok(());
        }
        if self.shared {
            // The shared buffers were made for the stream's declared size.
            return Err(CodecError::Protocol("the stream changed size (zero copy)"));
        }
        crate::println!("vcodec: reformat: disabling the output port");
        self.output_on = false;
        self.port_action(mmal::port_type::OUTPUT, mmal::action::DISABLE)?;
        crate::println!("vcodec: reformat: setting the new format");
        let mut o = self.output.clone();
        o.format = c.format;
        o.buffer_num = c
            .buffer_num_recommended
            .max(c.buffer_num_min)
            .max(OUTPUT_COUNT as u32);
        o.buffer_size = c.buffer_size_recommended.max(c.buffer_size_min);
        self.port_set(&o)?;
        self.output = self.port_get(mmal::port_type::OUTPUT)?;
        crate::println!(
            "vcodec: reformat: output {} buffers of {}, enabling",
            self.output.buffer_num,
            self.output.buffer_size
        );
        self.set_layout();
        self.ready.clear();
        self.outputs.clear();
        for _ in 0..self.output.buffer_num {
            self.outputs
                .push(Buffer::new(self.output.buffer_size as usize)?);
        }
        self.port_action(mmal::port_type::OUTPUT, mmal::action::ENABLE)?;
        self.output_on = true;
        for i in 0..self.outputs.len() {
            self.give_output(i)?;
        }
        Ok(())
    }

    /// A picture's pixels (I420), valid until [`recycle`](Self::recycle); empty in zero-copy
    /// mode (they are in the caller's buffer).
    pub fn pixels(&self, p: &Picture) -> &[u8] {
        let Some(map) = self.outputs[p.index].map() else {
            return &[];
        };
        // SAFETY: our buffer; the decoder does not have it until it is recycled.
        let all = unsafe { map.as_slice() };
        &all[..p.length.min(all.len())]
    }

    /// Gives a picture's buffer back to the decoder.
    pub fn recycle(&mut self, p: Picture) -> R<()> {
        if !self.shared && p.index < self.outputs.len() && !self.outputs[p.index].busy {
            self.give_output(p.index)?;
        }
        Ok(())
    }

    /// Zero copy: gives shared buffer `i` (empty, not shown any more) to the decoder.
    pub fn give(&mut self, i: usize) -> R<()> {
        if self.shared && i < self.outputs.len() && !self.outputs[i].busy {
            self.give_output(i)?;
        }
        Ok(())
    }
}

/// Decodes a JPEG file with the VideoCore (`resource` needs `rights::MEDIA`): the picture as
/// I420 (rows `layout.stride` bytes apart, `layout.rows` of them, then the two half-size
/// chroma planes) and its layout. Up to `max_pixels` pixels (larger pictures are refused
/// before decoding: the firmware's memory is small).
pub fn decode_jpeg(resource: &Handle, data: &[u8], max_pixels: u64) -> R<(Layout, Vec<u8>)> {
    let (w, h) = jpeg_size(data).ok_or(CodecError::Protocol("not a JPEG file"))?;
    if w as u64 * h as u64 > max_pixels {
        return Err(CodecError::Protocol("the picture is too large"));
    }
    // The whole file in one buffer: each buffer is a frame's end.
    let mut c = Codec::new_jpeg_decoder(resource, data.len().next_multiple_of(4096))?;
    if c.input_size() < data.len() {
        return Err(CodecError::Protocol("the file is larger than the decoder's buffer"));
    }
    let sent = c.send(0, mmal::flag::EOS, |buf| {
        buf[..data.len()].copy_from_slice(data);
        data.len()
    })?;
    if !sent {
        return Err(CodecError::Protocol("no input buffer"));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(p) = c.poll(Duration::from_millis(200))? {
            let px = c.pixels(&p).to_vec();
            let layout = c.layout;
            c.recycle(p)?;
            if !px.is_empty() {
                return Ok((layout, px));
            }
        }
        if c.eos {
            break;
        }
    }
    Err(CodecError::Protocol("no picture came out"))
}

/// A JPEG's width and height from its start-of-frame marker (baseline or progressive).
pub fn jpeg_size(d: &[u8]) -> Option<(u32, u32)> {
    if d.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut i = 2;
    while i + 4 <= d.len() {
        if d[i] != 0xff {
            return None;
        }
        let m = d[i + 1];
        if m == 0xff {
            i += 1; // fill byte
            continue;
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        // SOF0..SOF15 except DHT (c4), JPG (c8) and DAC (cc).
        if (0xc0..=0xcf).contains(&m) && !matches!(m, 0xc4 | 0xc8 | 0xcc) {
            let s = d.get(i + 5..i + 9)?;
            let h = u16::from_be_bytes([s[0], s[1]]) as u32;
            let w = u16::from_be_bytes([s[2], s[3]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += 2 + len;
    }
    None
}
