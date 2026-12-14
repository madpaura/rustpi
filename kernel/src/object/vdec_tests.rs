//! Self-tests of the decoder object against `vibe-vdec`'s simulated decoder: packets in with
//! back-pressure, events out (a buffer set, pictures in order with their timestamps, the end
//! after a drain), pictures read through the buffer VMOs exactly as the model says, releases by
//! ticket, a flush that keeps the set, and the lifetime rules (closing powers the decoder down;
//! a buffer VMO outlives the session, its memory freed only after it).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use vibe_abi::{VdecEvent, signals, vdec};
use vibe_vdec::driver::{Decoder, Next};
use vibe_vdec::io::Io;
use vibe_vdec::layout::Geometry;
use vibe_vdec::session::{Config, Error as VError};
use vibe_vdec::sim::Sim;
use vibe_vdec::synth::{self, Model, Spec};

use super::{Backend, CLOSING, Fail, VideoDecoder, start};
use crate::mm::{PAGE_SIZE, PhysAddr, frame};
use crate::object::vmo::PageSource;
use crate::object::{Error, KernelObject};
use crate::time::Instant;

/// Test pages alive (each `TestPages` counts once).
static PAGES_LIVE: AtomicUsize = AtomicUsize::new(0);
/// The simulated decoder was closed.
static CLOSED: AtomicBool = AtomicBool::new(false);

/// Kernel pages standing for a block of the simulator's memory: the pictures are copied there
/// when they come out (the board's decoder writes the real memory itself).
struct TestPages {
    pa: PhysAddr,
    pages: usize,
}

impl TestPages {
    fn new(size: u32) -> Arc<TestPages> {
        let pages = (size as usize).div_ceil(PAGE_SIZE);
        let pa = frame::alloc_pages_zeroed(pages).expect("test pages");
        PAGES_LIVE.fetch_add(1, Ordering::AcqRel);
        Arc::new(TestPages { pa, pages })
    }

    fn write(&self, data: &[u8]) {
        let n = data.len().min(self.pages * PAGE_SIZE);
        // SAFETY: the pages are this object's, direct-mapped, `n` bytes inside them.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.pa.to_virt().as_usize() as *mut u8,
                n,
            )
        };
    }
}

impl Drop for TestPages {
    fn drop(&mut self) {
        frame::free_pages(self.pa, self.pages);
        PAGES_LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PageSource for TestPages {
    fn page(&self, idx: usize) -> PhysAddr {
        self.pa.add(idx * PAGE_SIZE)
    }
}

struct SimBackend {
    sim: Sim,
    fw: Vec<u8>,
    dec: Option<Decoder>,
    pages: BTreeMap<u32, Arc<TestPages>>,
}

impl SimBackend {
    fn cfg() -> Config {
        Config {
            fifo_size: 1 << 20,
            ..Config::default()
        }
    }

    fn new() -> SimBackend {
        let fw = Sim::fake_firmware();
        let mut sim = Sim::new(0x1000_0000, 8 << 20, &fw);
        let dec = Decoder::open(&mut sim, &fw, Self::cfg()).expect("sim open");
        SimBackend {
            sim,
            fw,
            dec: Some(dec),
            pages: BTreeMap::new(),
        }
    }

    fn parts(&mut self) -> Result<(&mut Decoder, &mut Sim), VError> {
        Ok((self.dec.as_mut().ok_or(VError::Closed)?, &mut self.sim))
    }
}

impl Backend for SimBackend {
    fn feed(&mut self, data: &[u8], timestamp: u64) -> Result<bool, VError> {
        let (d, s) = self.parts()?;
        d.feed(s, data, timestamp, 0)
    }

    fn next(&mut self) -> Result<Next, VError> {
        let (d, s) = self.parts()?;
        let n = d.next(s, 0)?;
        // Pages for the blocks the simulator handed out (the board's are the blocks themselves).
        if let Some((_, blocks)) = self.dec.as_ref().and_then(|d| d.session().picture_blocks()) {
            for b in blocks {
                self.pages
                    .entry(b.pa)
                    .or_insert_with(|| TestPages::new(b.size));
            }
        }
        if let Next::Picture(p) = n {
            let mut buf = vec![0u8; p.size as usize];
            self.sim.mem_read(p.pa, &mut buf);
            if let Some(tp) = self.pages.get(&p.pa) {
                tp.write(&buf);
            }
        }
        Ok(n)
    }

    fn release(&mut self, index: u8) -> Result<(), VError> {
        let (d, s) = self.parts()?;
        d.release(s, index)
    }

    fn drain(&mut self) -> Result<bool, VError> {
        let (d, s) = self.parts()?;
        d.drain(s, 0)
    }

    fn flush(&mut self) -> Result<(), Fail> {
        let kept = self
            .dec
            .take()
            .and_then(|d| d.stop_keeping(&mut self.sim).1);
        let d = Decoder::open_with(&mut self.sim, &self.fw, Self::cfg(), kept)
            .map_err(super::fail_of)?;
        self.dec = Some(d);
        Ok(())
    }

    fn buffers(&self) -> Option<(Geometry, Vec<Arc<dyn PageSource>>)> {
        let (g, blocks) = self.dec.as_ref()?.session().picture_blocks()?;
        let v = blocks
            .iter()
            .map(|b| {
                self.pages
                    .get(&b.pa)
                    .cloned()
                    .map(|p| p as Arc<dyn PageSource>)
            })
            .collect::<Option<Vec<_>>>()?;
        Some((g, v))
    }

    fn needs_timer(&self) -> bool {
        self.dec.as_ref().is_some_and(|d| {
            let s = d.session();
            s.in_flight() || (s.draining() && !s.ended())
        })
    }

    fn wait(&mut self, kick: &AtomicBool, timeout: Option<Duration>) {
        // The simulator runs on its own clock: the timeout passes there at once; the thread
        // looks again a millisecond later (tests only: no interrupt to sleep for).
        if let Some(t) = timeout {
            self.sim.sleep_us(t.as_micros() as u32);
        }
        if !kick.load(Ordering::Acquire) {
            crate::sched::sleep(Duration::from_millis(1));
        }
    }

    fn cpu_read(&mut self, _index: u8) {}

    fn waker(&self) -> fn() {
        || {}
    }

    fn close(mut self: Box<Self>) -> (u64, u64) {
        let st = self
            .dec
            .take()
            .map(|d| d.close(&mut self.sim))
            .unwrap_or_default();
        assert!(!self.sim.powered());
        assert_eq!(self.sim.allocated_bytes(), 0);
        CLOSED.store(true, Ordering::Release);
        (st.packets, st.pictures)
    }
}

fn wait_for(o: &VideoDecoder, sig: u32) {
    let s = o.signals().unwrap();
    let r = crate::object::signal::wait(
        &[(s, sig)],
        Some(Instant::now() + Duration::from_secs(5)),
        || false,
    );
    assert_eq!(
        r,
        crate::object::signal::WaitOutcome::Satisfied,
        "signal {sig:#x}"
    );
}

fn next(o: &VideoDecoder) -> VdecEvent {
    loop {
        match o.next() {
            Ok(e) => return e,
            Err(Error::SHOULD_WAIT) => wait_for(o, signals::READABLE),
            Err(e) => panic!("next: {e:?}"),
        }
    }
}

fn feed(o: &VideoDecoder, data: &[u8], ts: u64) {
    loop {
        match o.feed(data.to_vec(), ts) {
            Ok(()) => return,
            Err(Error::SHOULD_WAIT) => wait_for(o, signals::WRITABLE),
            Err(e) => panic!("feed: {e:?}"),
        }
    }
}

/// The picture of an event as read through its buffer's VMO, hashed as the board check does.
fn hash(vmo: &crate::object::vmo::Vmo, e: &VdecEvent, pitch: u32, chroma: u32) -> u64 {
    let mut h = vibe_vdec::hash::Fnv::new();
    let mut row = vec![0u8; e.width as usize];
    for y in 0..e.height {
        vmo.read((y * pitch) as usize, &mut row).unwrap();
        h.write(&row);
    }
    let mut row = vec![0u8; synth::nv12_chroma_bytes(e.width)];
    for y in 0..e.height.div_ceil(2) {
        vmo.read((chroma + y * pitch) as usize, &mut row).unwrap();
        h.write(&row);
    }
    h.finish()
}

crate::ktest!(
    fn vdec_object_against_the_simulated_decoder() {
        CLOSED.store(false, Ordering::Release);
        let spec = Spec::new(176, 144, 12, 4, 8);
        let s = synth::stream(spec).unwrap();
        let aus = vibe_vdec::annexb::access_units(&s);
        let mut want = Vec::new();
        let mut m = Model::new(spec).unwrap();
        while m.advance() {
            want.push(m.hash());
        }
        let o = start(Box::new(SimBackend::new())).expect("object");
        // Refusals of bad input.
        assert_eq!(o.feed(Vec::new(), 0), Err(Error::INVALID));
        assert_eq!(o.feed(vec![1], u64::MAX), Err(Error::INVALID));
        assert_eq!(o.control(9), Err(Error::INVALID));
        assert_eq!(o.release(0, 1).unwrap_err(), Error::BAD_STATE);
        for (i, &(b, e)) in aus.iter().enumerate() {
            feed(&o, &s[b..e], i as u64);
        }
        o.control(vdec::CONTROL_DRAIN).unwrap();
        // Drained: nothing more is taken.
        assert_eq!(o.feed(vec![0, 0, 1, 9], 99), Err(Error::BAD_STATE));
        let f = next(&o);
        assert_eq!(f.kind, vdec::EVENT_FORMAT);
        assert_eq!((f.width, f.height, f.set), (176, 144, 1));
        let mut vmos = Vec::new();
        let mut layout = None;
        for i in 0..f.count {
            let (vmo, l) = o.buffer(f.set, i).unwrap();
            assert_eq!((l.width, l.height, l.format), (176, 144, vdec::FORMAT_NV12));
            assert!(vmo.contiguous().is_some());
            layout = Some(l);
            vmos.push(vmo);
        }
        assert_eq!(o.buffer(f.set + 1, 0).err(), Some(Error::NOT_FOUND));
        assert_eq!(o.buffer(f.set, f.count).err(), Some(Error::NOT_FOUND));
        let l = layout.unwrap();
        let mut got = 0;
        loop {
            let e = next(&o);
            match e.kind {
                vdec::EVENT_PICTURE => {
                    assert_eq!(e.timestamp, got);
                    let vmo = &vmos[e.index as usize];
                    assert_eq!(
                        hash(vmo, &e, l.pitches[0], l.offsets[1]),
                        want[got as usize]
                    );
                    o.release(e.index, e.ticket).unwrap();
                    // Released twice: refused, harmless.
                    assert_eq!(o.release(e.index, e.ticket), Err(Error::BAD_STATE));
                    got += 1;
                }
                vdec::EVENT_END => break,
                k => panic!("event {k}: {e:?}"),
            }
        }
        assert_eq!(got, 12);
        // A flush (a seek back to the start): the same set, no new announcement, exact pictures.
        o.control(vdec::CONTROL_FLUSH).unwrap();
        for (i, &(b, e)) in aus[..4].iter().enumerate() {
            feed(&o, &s[b..e], 100 + i as u64);
        }
        o.control(vdec::CONTROL_DRAIN).unwrap();
        let mut again = 0;
        let mut kept = None;
        loop {
            let e = next(&o);
            match e.kind {
                vdec::EVENT_PICTURE => {
                    assert_eq!((e.set, e.timestamp), (1, 100 + again));
                    let vmo = &vmos[e.index as usize];
                    assert_eq!(
                        hash(vmo, &e, l.pitches[0], l.offsets[1]),
                        want[again as usize]
                    );
                    if kept.is_none() {
                        // Held to the end: the session closes with it out.
                        kept = Some(e);
                    } else {
                        o.release(e.index, e.ticket).unwrap();
                    }
                    again += 1;
                }
                vdec::EVENT_END => break,
                k => panic!("event {k} after the flush: {e:?}"),
            }
        }
        assert_eq!(again, 4);
        // Closing (the last handle): the decoder powers down, the buffers stay while a VMO does.
        let live = PAGES_LIVE.load(Ordering::Acquire);
        assert!(live > 0);
        drop(o);
        let t = Instant::now();
        while CLOSING.load(Ordering::Acquire) > 0 && t.elapsed() < Duration::from_secs(5) {
            crate::sched::sleep(Duration::from_millis(1));
        }
        assert!(CLOSED.load(Ordering::Acquire));
        let keep = vmos.swap_remove(kept.unwrap().index as usize);
        drop(vmos);
        assert_eq!(PAGES_LIVE.load(Ordering::Acquire), 1);
        let e = kept.unwrap();
        assert_eq!(hash(&keep, &e, l.pitches[0], l.offsets[1]), want[0]);
        drop(keep);
        assert_eq!(PAGES_LIVE.load(Ordering::Acquire), 0);
    }
);
