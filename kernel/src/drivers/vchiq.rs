//! VCHIQ: the message channel between the ARM and the VideoCore firmware (Raspberry Pi), which
//! the firmware's media services (MMAL video decode and image processing, audio) are reached
//! through.
//!
//! Shared memory, written by both sides (we are the "slave", the VideoCore the "master"):
//!
//! * **Slot zero** (one 4 KiB slot): magic, version, geometry, then each side's shared state —
//!   its slot range, its write position (`tx_pos`), the queue of slots it may write (refilled by
//!   the reader as it recycles them), and four "remote events" (`armed`/`fired` pairs: a
//!   doorbell rings only for an armed event).
//! * **Message slots** (4 KiB each, half for each side): messages of an 8-byte header (`msgid`:
//!   type, source port, destination port; `size`) and the data, 8-byte aligned, never across a
//!   slot (the rest of a slot is padding). The reader follows the writer's `tx_pos`, and gives
//!   each slot back once it has read all of it.
//! * **Fragments**: for bulk receives whose ends are not cache-line aligned, the VideoCore
//!   writes the partial lines there and we copy them in.
//!
//! The ARM rings the VideoCore through the doorbell register `BELL2`; the VideoCore rings us
//! through `BELL0`'s interrupt. The memory's bus address goes to the firmware with the mailbox
//! tag `VCHIQ_INIT`. A kernel thread does all receiving (woken by the doorbell; idle otherwise);
//! messages are copied out of the slots at once, so slots go back without waiting for clients.
//!
//! Services are opened by four-character code (`mmal`, `AUDS`...): `CONNECT` once, then `OPEN`
//! (answered `OPENACK` with the firmware's port), then `DATA` messages each way and bulk
//! transfers (a pagelist — the buffer's pages by bus address — sent with `BULK_TX`/`BULK_RX`,
//! answered `*_DONE` with the byte count, in order per direction).
//!
//! Layout and protocol follow the VideoCore firmware's (VCHIQ version 8, compatible down to 3).

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use core::time::Duration;

use crate::arch::cpu;
use crate::drivers::bcm2835_mbox as mbox;
use crate::dtb;
use crate::irq;
use crate::mm::frame::PhysPages;
use crate::mm::mmio::MmioRegion;
use crate::mm::{MapFlags, PAGE_SIZE, PhysAddr, kernel_space, vm};
use crate::sync::{Event, Mutex, Once, SpinLock};
use crate::{bootargs, info, sched, warn};

const SLOT_SIZE: usize = 4096;
const SLOTS_PER_SIDE_MAX: u32 = 64;
/// Slot zero plus 32 slots a side (what the firmware expects: as Linux sizes it).
const TOTAL_SLOTS: usize = 1 + 2 * 32;
const CACHE_LINE: usize = 64;
const FRAGMENT_SIZE: usize = 2 * CACHE_LINE;
const FRAGMENTS: usize = 64;
const MAGIC: u32 = fourcc(*b"VCHI");
const VERSION: u16 = 8;
const VERSION_MIN: u16 = 3;
/// Debug words at the end of each shared state (the firmware is built with them).
const DEBUG_MAX: u32 = 11;

/// Slot zero: header fields, then the master's and the slave's shared state.
const SZ_MAGIC: usize = 0;
const SZ_VERSION: usize = 4;
const SZ_SIZE: usize = 8;
const SZ_SLOT_SIZE: usize = 12;
const SZ_MAX_SLOTS: usize = 16;
const SZ_MAX_SLOTS_PER_SIDE: usize = 20;
const SZ_PLATFORM: usize = 24;
const SZ_MASTER: usize = 32;
const SHARED_SIZE: usize = 372;
const SZ_SLAVE: usize = SZ_MASTER + SHARED_SIZE;
/// The whole of slot zero: the two states and 128 slot-info words.
const SLOT_ZERO_SIZE: usize = SZ_SLAVE + SHARED_SIZE + 128 * 4;

/// A shared state's fields (offsets from its start).
const SS_INITIALISED: usize = 0;
const SS_SLOT_FIRST: usize = 4;
const SS_SLOT_LAST: usize = 8;
const SS_SLOT_SYNC: usize = 12;
const SS_TRIGGER: usize = 16;
const SS_TX_POS: usize = 28;
const SS_RECYCLE: usize = 32;
const SS_SLOT_QUEUE_RECYCLE: usize = 44;
const SS_SYNC_TRIGGER: usize = 48;
const SS_SYNC_RELEASE: usize = 60;
const SS_SLOT_QUEUE: usize = 72;
const SS_DEBUG: usize = SS_SLOT_QUEUE + SLOTS_PER_SIDE_MAX as usize * 4;
const _: () = assert!(SS_DEBUG + DEBUG_MAX as usize * 4 == SHARED_SIZE);
const _: () = assert!(SLOT_ZERO_SIZE == 1288 && SLOT_ZERO_SIZE <= SLOT_SIZE);
/// A remote event: `armed`, `fired`, unused.
const EV_ARMED: usize = 0;
const EV_FIRED: usize = 4;

/// Message types.
const MSG_PADDING: u32 = 0;
const MSG_CONNECT: u32 = 1;
const MSG_OPEN: u32 = 2;
const MSG_OPENACK: u32 = 3;
const MSG_CLOSE: u32 = 4;
const MSG_DATA: u32 = 5;
const MSG_BULK_RX: u32 = 6;
const MSG_BULK_TX: u32 = 7;
const MSG_BULK_RX_DONE: u32 = 8;
const MSG_BULK_TX_DONE: u32 = 9;

/// Doorbell registers (the node's `reg`): ours (read clears), the VideoCore's.
const BELL0: usize = 0x00;
const BELL2: usize = 0x08;
const BELL_ACTIVE: u32 = 1 << 2;

/// Mailbox tag handing the slot memory's bus address to the firmware.
const TAG_VCHIQ_INIT: u32 = 0x0004_8010;

/// Pagelist types.
const PAGELIST_WRITE: u16 = 0;
const PAGELIST_READ: u16 = 1;
const PAGELIST_READ_WITH_FRAGMENTS: u16 = 2;

const CONNECT_WAIT: Duration = Duration::from_secs(2);
const OPEN_WAIT: Duration = Duration::from_secs(2);
const BULK_WAIT: Duration = Duration::from_secs(10);

/// A four-character code as VCHIQ packs it (first character in the top byte).
pub const fn fourcc(c: [u8; 4]) -> u32 {
    (c[0] as u32) << 24 | (c[1] as u32) << 16 | (c[2] as u32) << 8 | c[3] as u32
}

const fn make_msg(kind: u32, src: u32, dst: u32) -> u32 {
    kind << 24 | (src & 0xfff) << 12 | (dst & 0xfff)
}

/// Header plus data, rounded up to the header size.
const fn stride(size: usize) -> usize {
    (size + 8 + 7) & !7
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No VCHIQ on this machine, or it failed to start.
    Absent,
    /// The firmware did not answer in time.
    Timeout,
    /// The firmware refused (no such service, closed).
    Refused,
    /// A message larger than a slot, or a bad buffer.
    Invalid,
    NoMemory,
}

/// Service states.
const SRV_OPENING: u8 = 0;
const SRV_OPEN: u8 = 1;
const SRV_CLOSED: u8 = 2;

/// One bulk transfer waiting for its `*_DONE`.
struct Bulk {
    done: Arc<BulkDone>,
}

pub struct BulkDone {
    event: Event,
    /// Bytes transferred (negative: aborted), valid once `event` is set.
    actual: AtomicU32,
}

/// A callback and its context.
pub type Notify = (fn(usize), usize);

/// An open service.
pub struct Service {
    pub fourcc: u32,
    localport: u32,
    remoteport: AtomicU32,
    state: AtomicU8,
    opened: Event,
    /// Messages received, oldest first.
    rx: SpinLock<VecDeque<Vec<u8>>>,
    /// Set while `rx` holds messages (and when the service closes).
    pub readable: Event,
    /// Bulks waiting for their completion: transmit, receive.
    bulks: [SpinLock<VecDeque<Bulk>>; 2],
    /// Called (any context) when a message arrives or the service closes.
    notify: SpinLock<Option<Notify>>,
}

impl Service {
    /// The oldest message received, if any.
    pub fn recv(&self) -> Option<Vec<u8>> {
        let mut q = self.rx.lock();
        let m = q.pop_front();
        if q.is_empty() && self.state.load(Ordering::Acquire) != SRV_CLOSED {
            self.readable.reset();
        }
        m
    }

    /// Puts a message back at the front (a receiver whose buffer was too small).
    pub fn unrecv(&self, m: Vec<u8>) {
        self.rx.lock().push_front(m);
        self.readable.set();
    }

    /// Waits up to `timeout` for a message.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Vec<u8>> {
        if let Some(m) = self.recv() {
            return Some(m);
        }
        self.readable.wait_timeout(timeout);
        self.recv()
    }

    pub fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) == SRV_CLOSED
    }

    /// Installs the arrival callback (`None` removes it).
    pub fn set_notify(&self, f: Option<Notify>) {
        *self.notify.lock() = f;
    }

    fn signal(&self) {
        self.readable.set();
        if let Some((f, ctx)) = *self.notify.lock() {
            f(ctx);
        }
    }
}

/// The sending side's position (under its mutex).
struct Tx {
    /// Our write position (bytes since the start: slot queue index and offset).
    pos: u32,
    /// The slot being written (its index), when `pos` is inside one.
    slot: u32,
}

pub struct Vchiq {
    /// The BCM2711's firmware: pagelists carry 36-bit physical addresses.
    addr36: bool,
    /// Slot memory (uncached view) and its bus address.
    shm: usize,
    shm_bus: u32,
    regs: MmioRegion,
    /// Our receive position in the VideoCore's stream (the receive thread's; a mutex because
    /// handling a message may send one, which may sleep).
    rx_pos: Mutex<u32>,
    tx: Mutex<Tx>,
    /// Slots of ours given back by the VideoCore so far (slot queue index).
    slots_available: AtomicU32,
    slot_freed: Event,
    /// Set by the doorbell interrupt: the receive thread has work.
    doorbell: Event,
    connected: Event,
    services: SpinLock<Vec<Arc<Service>>>,
    next_port: AtomicU32,
    /// Free fragment buffers (indices).
    fragments: SpinLock<Vec<u8>>,
    /// Serialises bulk requests (a pagelist page each).
    bulk_lock: Mutex<()>,
}

static VCHIQ: Once<&'static Vchiq> = Once::new();

/// The running instance (after the late-init stage), if this machine has one.
pub fn get() -> Option<&'static Vchiq> {
    VCHIQ.get().copied()
}

fn dsb() {
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

impl Vchiq {
    fn r32(&self, off: usize) -> u32 {
        debug_assert!(off + 4 <= TOTAL_SLOTS * SLOT_SIZE + FRAGMENTS * FRAGMENT_SIZE);
        // SAFETY: `off` is inside the shared memory mapping (all callers use the fixed layout or
        // a slot index checked against the slot count); 4-byte aligned.
        unsafe { core::ptr::read_volatile((self.shm + off) as *const u32) }
    }

    fn w32(&self, off: usize, v: u32) {
        // SAFETY: as in `r32`.
        unsafe { core::ptr::write_volatile((self.shm + off) as *mut u32, v) }
    }

    fn slot_off(&self, slot: u32) -> Option<usize> {
        ((slot as usize) < TOTAL_SLOTS).then_some(slot as usize * SLOT_SIZE)
    }

    /// Signals one of the VideoCore's events: fired, and the doorbell if it waits.
    fn signal_remote(&self, event: usize) {
        dsb();
        self.w32(SZ_MASTER + event + EV_FIRED, 1);
        dsb();
        if self.r32(SZ_MASTER + event + EV_ARMED) != 0 {
            self.regs.write32(BELL2, 0);
        }
    }

    /// Lays out slot zero and our shared state.
    fn init_slots(&self) {
        let total = TOTAL_SLOTS - 1;
        let half = (total / 2) as u32;
        // SAFETY: slot zero lies inside the mapping.
        unsafe { core::ptr::write_bytes(self.shm as *mut u8, 0, SLOT_ZERO_SIZE) };
        self.w32(SZ_MAGIC, MAGIC);
        self.w32(SZ_VERSION, VERSION as u32 | (VERSION_MIN as u32) << 16);
        self.w32(SZ_SIZE, SLOT_ZERO_SIZE as u32);
        self.w32(SZ_SLOT_SIZE, SLOT_SIZE as u32);
        self.w32(SZ_MAX_SLOTS, 128);
        self.w32(SZ_MAX_SLOTS_PER_SIDE, SLOTS_PER_SIDE_MAX);
        self.w32(SZ_PLATFORM, self.shm_bus + (TOTAL_SLOTS * SLOT_SIZE) as u32);
        self.w32(SZ_PLATFORM + 4, FRAGMENTS as u32);
        let first = 1u32;
        self.w32(SZ_MASTER + SS_SLOT_SYNC, first);
        self.w32(SZ_MASTER + SS_SLOT_FIRST, first + 1);
        self.w32(SZ_MASTER + SS_SLOT_LAST, first + half - 1);
        self.w32(SZ_SLAVE + SS_SLOT_SYNC, first + half);
        self.w32(SZ_SLAVE + SS_SLOT_FIRST, first + half + 1);
        self.w32(SZ_SLAVE + SS_SLOT_LAST, first + total as u32 - 1);
        // Our slots, all available to write.
        let (s0, s1) = (first + half + 1, first + total as u32 - 1);
        for (i, s) in (s0..=s1).enumerate() {
            self.w32(SZ_SLAVE + SS_SLOT_QUEUE + 4 * i, s);
        }
        let n = s1 - s0 + 1;
        self.slots_available.store(n, Ordering::Release);
        self.w32(SZ_SLAVE + SS_SLOT_QUEUE_RECYCLE, n);
        self.w32(SZ_SLAVE + SS_TX_POS, 0);
        // The sync slot starts empty (a padding message) and released.
        let sync = (first + half) as usize * SLOT_SIZE;
        self.w32(sync, make_msg(MSG_PADDING, 0, 0));
        self.w32(SZ_SLAVE + SS_SYNC_RELEASE + EV_FIRED, 1);
        self.w32(SZ_SLAVE + SS_DEBUG, DEBUG_MAX);
        // Fragments: all free.
        *self.fragments.lock() = (0..FRAGMENTS as u8).collect();
        dsb();
        self.w32(SZ_SLAVE + SS_INITIALISED, 1);
        dsb();
    }

    /// Writes one message into our slots and tells the VideoCore. Waits (bounded) for a slot.
    fn queue(&self, msgid: u32, data: &[u8]) -> Result<(), Error> {
        let st = stride(data.len());
        if st > SLOT_SIZE {
            return Err(Error::Invalid);
        }
        let mut tx = self.tx.lock();
        let mut pos = tx.pos;
        let room = SLOT_SIZE - pos as usize % SLOT_SIZE;
        if !(pos as usize).is_multiple_of(SLOT_SIZE) && st > room {
            // The rest of this slot: padding.
            let at = self.slot_off(tx.slot).ok_or(Error::Invalid)? + pos as usize % SLOT_SIZE;
            self.w32(at + 4, (room - 8) as u32);
            self.w32(at, make_msg(MSG_PADDING, 0, 0));
            pos += room as u32;
        }
        if (pos as usize).is_multiple_of(SLOT_SIZE) {
            let qi = pos / SLOT_SIZE as u32;
            let mut waited = false;
            while qi >= self.slots_available.load(Ordering::Acquire) {
                if waited {
                    return Err(Error::Timeout);
                }
                // Flush what we have so the VideoCore reads (and recycles) it.
                self.slot_freed.reset();
                dsb();
                self.w32(SZ_SLAVE + SS_TX_POS, pos);
                self.signal_remote(SS_TRIGGER);
                if qi < self.slots_available.load(Ordering::Acquire) {
                    break;
                }
                self.slot_freed.wait_timeout(Duration::from_secs(1));
                waited = true;
            }
            tx.slot = self.r32(SZ_SLAVE + SS_SLOT_QUEUE + 4 * (qi % SLOTS_PER_SIDE_MAX) as usize);
        }
        let at = self.slot_off(tx.slot).ok_or(Error::Invalid)? + pos as usize % SLOT_SIZE;
        // SAFETY: `at + 8 + data.len()` stays inside the slot (`st <= room` of a slot), which is
        // inside the mapping.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (self.shm + at + 8) as *mut u8,
                data.len(),
            )
        };
        self.w32(at + 4, data.len() as u32);
        self.w32(at, msgid);
        pos += st as u32;
        tx.pos = pos;
        dsb();
        self.w32(SZ_SLAVE + SS_TX_POS, pos);
        drop(tx);
        self.signal_remote(SS_TRIGGER);
        Ok(())
    }

    fn service_by_port(&self, port: u32) -> Option<Arc<Service>> {
        self.services
            .lock()
            .iter()
            .find(|s| s.localport == port)
            .cloned()
    }

    /// Reads everything the VideoCore has written since last time.
    fn parse_rx(&self) {
        let mut rx_pos = self.rx_pos.lock();
        loop {
            let tx_pos = self.r32(SZ_MASTER + SS_TX_POS);
            dsb();
            if *rx_pos == tx_pos {
                break;
            }
            let qi = (*rx_pos / SLOT_SIZE as u32) % SLOTS_PER_SIDE_MAX;
            let slot = self.r32(SZ_MASTER + SS_SLOT_QUEUE + 4 * qi as usize);
            let Some(base) = self.slot_off(slot) else {
                warn!("vchiq: the firmware wrote to slot {}: stopping", slot);
                *rx_pos = tx_pos;
                break;
            };
            let in_slot = *rx_pos as usize % SLOT_SIZE;
            let at = base + in_slot;
            let msgid = self.r32(at);
            let size = self.r32(at + 4) as usize;
            if in_slot + stride(size) > SLOT_SIZE {
                warn!("vchiq: message of {} bytes past its slot: stopping", size);
                *rx_pos = tx_pos;
                break;
            }
            let mut data = alloc::vec![0u8; size];
            // SAFETY: inside the slot, checked above.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (self.shm + at + 8) as *const u8,
                    data.as_mut_ptr(),
                    size,
                )
            };
            self.handle(msgid, data);
            *rx_pos += stride(size) as u32;
            if (*rx_pos as usize).is_multiple_of(SLOT_SIZE) {
                // Read all of it: give the slot back.
                let r = self.r32(SZ_MASTER + SS_SLOT_QUEUE_RECYCLE);
                self.w32(
                    SZ_MASTER + SS_SLOT_QUEUE + 4 * (r % SLOTS_PER_SIDE_MAX) as usize,
                    slot,
                );
                dsb();
                self.w32(SZ_MASTER + SS_SLOT_QUEUE_RECYCLE, r.wrapping_add(1));
                self.signal_remote(SS_RECYCLE);
            }
        }
    }

    fn handle(&self, msgid: u32, data: Vec<u8>) {
        let kind = msgid >> 24;
        let src = (msgid >> 12) & 0xfff;
        let dst = msgid & 0xfff;
        let le32 = |b: &[u8]| {
            b.get(..4)
                .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        };
        match kind {
            MSG_PADDING => {}
            MSG_CONNECT => self.connected.set(),
            MSG_OPENACK => {
                if let Some(s) = self.service_by_port(dst)
                    && s.state.load(Ordering::Acquire) == SRV_OPENING
                {
                    s.remoteport.store(src, Ordering::Release);
                    s.state.store(SRV_OPEN, Ordering::Release);
                    s.opened.set();
                }
            }
            MSG_OPEN => {
                // We offer no services: refuse.
                let _ = self.queue(make_msg(MSG_CLOSE, 0, src), &[]);
            }
            MSG_CLOSE => {
                let s = self.service_by_port(dst).or_else(|| {
                    self.services
                        .lock()
                        .iter()
                        .find(|s| s.remoteport.load(Ordering::Acquire) == src)
                        .cloned()
                });
                if let Some(s) = s {
                    let was = s.state.swap(SRV_CLOSED, Ordering::AcqRel);
                    if was == SRV_OPEN {
                        // Acknowledge.
                        let _ = self.queue(make_msg(MSG_CLOSE, s.localport, src), &[]);
                    }
                    s.opened.set();
                    for q in &s.bulks {
                        for b in q.lock().drain(..) {
                            b.done.actual.store(u32::MAX, Ordering::Release);
                            b.done.event.set();
                        }
                    }
                    s.signal();
                }
            }
            MSG_DATA => {
                if let Some(s) = self.service_by_port(dst)
                    && s.remoteport.load(Ordering::Acquire) == src
                    && s.state.load(Ordering::Acquire) == SRV_OPEN
                {
                    s.rx.lock().push_back(data);
                    s.signal();
                }
            }
            MSG_BULK_RX_DONE | MSG_BULK_TX_DONE => {
                let dir = if kind == MSG_BULK_TX_DONE { 0 } else { 1 };
                if let Some(s) = self.service_by_port(dst)
                    && let Some(b) = s.bulks[dir].lock().pop_front()
                {
                    b.done
                        .actual
                        .store(le32(&data).unwrap_or(u32::MAX), Ordering::Release);
                    b.done.event.set();
                }
            }
            // Pause/resume, keep-alive use counts: nothing to do for us.
            _ => {}
        }
    }

    /// Takes back the slots the VideoCore has finished reading.
    fn process_recycled(&self) {
        let r = self.r32(SZ_SLAVE + SS_SLOT_QUEUE_RECYCLE);
        dsb();
        if self.slots_available.swap(r, Ordering::AcqRel) != r {
            self.slot_freed.set();
        }
    }

    /// Waits for one of our events: arms it, sleeps unless already fired.
    fn take_event(&self, ev: usize) -> bool {
        let fired = self.r32(SZ_SLAVE + ev + EV_FIRED) != 0;
        if fired {
            self.w32(SZ_SLAVE + ev + EV_ARMED, 0);
            self.w32(SZ_SLAVE + ev + EV_FIRED, 0);
            dsb();
        }
        fired
    }

    fn run(&self) -> ! {
        loop {
            self.doorbell.reset();
            self.w32(SZ_SLAVE + SS_TRIGGER + EV_ARMED, 1);
            self.w32(SZ_SLAVE + SS_RECYCLE + EV_ARMED, 1);
            dsb();
            let pending = self.r32(SZ_SLAVE + SS_TRIGGER + EV_FIRED) != 0
                || self.r32(SZ_SLAVE + SS_RECYCLE + EV_FIRED) != 0;
            if !pending {
                self.doorbell.wait();
            }
            if self.take_event(SS_RECYCLE) {
                self.process_recycled();
            }
            if self.take_event(SS_TRIGGER) {
                self.parse_rx();
            }
        }
    }

    /// Opens service `fourcc` (`client_id` 0), waiting for the firmware's answer.
    pub fn open(&self, fourcc: u32, version: u16, version_min: u16) -> Result<Arc<Service>, Error> {
        let port = self.next_port.fetch_add(1, Ordering::Relaxed);
        if port >= 0xfff {
            return Err(Error::NoMemory);
        }
        let s = Arc::new(Service {
            fourcc,
            localport: port,
            remoteport: AtomicU32::new(0xfff),
            state: AtomicU8::new(SRV_OPENING),
            opened: Event::new(),
            rx: SpinLock::new(VecDeque::new()),
            readable: Event::new(),
            bulks: [
                SpinLock::new(VecDeque::new()),
                SpinLock::new(VecDeque::new()),
            ],
            notify: SpinLock::new(None),
        });
        self.services.lock().push(s.clone());
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&fourcc.to_le_bytes());
        payload[8..10].copy_from_slice(&version.to_le_bytes());
        payload[10..12].copy_from_slice(&version_min.to_le_bytes());
        let r = self
            .queue(make_msg(MSG_OPEN, port, 0), &payload)
            .and_then(|_| {
                if !s.opened.wait_timeout(OPEN_WAIT) {
                    return Err(Error::Timeout);
                }
                if s.state.load(Ordering::Acquire) != SRV_OPEN {
                    return Err(Error::Refused);
                }
                Ok(())
            });
        if let Err(e) = r {
            self.services.lock().retain(|x| !Arc::ptr_eq(x, &s));
            return Err(e);
        }
        Ok(s)
    }

    /// Sends a message on an open service.
    pub fn send(&self, s: &Service, data: &[u8]) -> Result<(), Error> {
        if s.state.load(Ordering::Acquire) != SRV_OPEN {
            return Err(Error::Refused);
        }
        let remote = s.remoteport.load(Ordering::Acquire);
        self.queue(make_msg(MSG_DATA, s.localport, remote), data)
    }

    /// Closes a service (the firmware acknowledges; the service is forgotten at once).
    pub fn close(&self, s: &Arc<Service>) {
        if s.state.swap(SRV_CLOSED, Ordering::AcqRel) == SRV_OPEN {
            let remote = s.remoteport.load(Ordering::Acquire);
            let _ = self.queue(make_msg(MSG_CLOSE, s.localport, remote), &[]);
        }
        self.services.lock().retain(|x| !Arc::ptr_eq(x, s));
        s.signal();
    }

    /// A bulk transfer on `s`: `transmit` (our memory to the VideoCore) or receive, of `len`
    /// bytes at byte `offset` of the physically described buffer `runs` (page-aligned runs of
    /// pages, in order). Blocks until the VideoCore reports it done; returns the bytes moved.
    /// The buffer is reached through the direct map for cache maintenance (RAM pages).
    pub fn bulk(
        &self,
        s: &Service,
        transmit: bool,
        runs: &[(PhysAddr, usize)],
        offset: usize,
        len: usize,
    ) -> Result<usize, Error> {
        if s.state.load(Ordering::Acquire) != SRV_OPEN || len == 0 || offset >= PAGE_SIZE {
            return Err(Error::Invalid);
        }
        let total: usize = runs.iter().map(|r| r.1).sum::<usize>() * PAGE_SIZE;
        if offset.checked_add(len).is_none_or(|e| e > total) {
            return Err(Error::Invalid);
        }
        let _g = self.bulk_lock.lock();
        // The pagelist: length, type, offset, then one word per run of pages: (bus address |
        // pages - 1), at most 4096 pages (the low 12 bits count); on the BCM2711 (`addr36`)
        // (physical address >> 4 | pages - 1), at most 256 pages: the firmware reads 36-bit
        // addresses there (Linux's `use_36bit_addrs`), so every page of RAM is reachable.
        let page = PhysPages::zeroed_dma(1).ok_or(Error::NoMemory)?;
        let pl = page.as_mut_ptr() as *mut u32;
        let mut words: Vec<u32> = Vec::new();
        let mut left = len + offset;
        for &(pa, pages) in runs {
            let mut pa = pa;
            let mut pages = pages.min(left.div_ceil(PAGE_SIZE));
            while pages > 0 && left > 0 {
                let n = pages.min(if self.addr36 { 256 } else { 4096 });
                let word = if self.addr36 {
                    let a = pa.as_usize() as u64;
                    if a >> 36 != 0 {
                        return Err(Error::Invalid);
                    }
                    (a >> 4) as u32 & !0xff
                } else {
                    dma_bus(pa.as_usize() as u64).ok_or(Error::Invalid)? & !0xfff
                };
                words.push(word | (n as u32 - 1));
                pa = pa.add(n * PAGE_SIZE);
                pages -= n;
                left = left.saturating_sub(n * PAGE_SIZE);
            }
        }
        if 2 + words.len() > PAGE_SIZE / 4 {
            return Err(Error::Invalid);
        }
        let ragged =
            !offset.is_multiple_of(CACHE_LINE) || !(offset + len).is_multiple_of(CACHE_LINE);
        let frag = if !transmit && ragged {
            Some(self.fragments.lock().pop().ok_or(Error::NoMemory)?)
        } else {
            None
        };
        let kind = match (transmit, frag) {
            (true, _) => PAGELIST_WRITE,
            (false, None) => PAGELIST_READ,
            (false, Some(f)) => PAGELIST_READ_WITH_FRAGMENTS + f as u16,
        };
        // SAFETY: the page is ours and holds 2 + words.len() words (checked above).
        unsafe {
            pl.write(len as u32);
            pl.add(1).write(kind as u32 | (offset as u32) << 16);
            for (i, w) in words.iter().enumerate() {
                pl.add(2 + i).write(*w);
            }
        }
        cpu::dcache_clean_poc(pl as usize, 8 + 4 * words.len());
        // The data: written back before a transmit; for a receive, nothing dirty may later be
        // evicted over what the VideoCore writes.
        for_each_range(runs, offset, len, |va, n| {
            if transmit {
                cpu::dcache_clean_poc(va, n)
            } else {
                cpu::dcache_clean_inval_poc(va, n)
            }
        });
        let done = Arc::new(BulkDone {
            event: Event::new(),
            actual: AtomicU32::new(u32::MAX),
        });
        let dir = if transmit { 0 } else { 1 };
        s.bulks[dir].lock().push_back(Bulk { done: done.clone() });
        let pl_bus = dma_bus(page.pa().as_usize() as u64).ok_or(Error::Invalid)?;
        let mut payload = [0u8; 8];
        payload[..4].copy_from_slice(&pl_bus.to_le_bytes());
        payload[4..].copy_from_slice(&(len as u32).to_le_bytes());
        let remote = s.remoteport.load(Ordering::Acquire);
        let msg = if transmit { MSG_BULK_TX } else { MSG_BULK_RX };
        let sent = self.queue(make_msg(msg, s.localport, remote), &payload);
        let ok = sent.is_ok() && done.event.wait_timeout(BULK_WAIT);
        if !ok {
            // The VideoCore may still use the pagelist page: keep it (a leak, logged, rather
            // than a page it can write into after reuse).
            core::mem::forget(page);
            warn!("vchiq: bulk of {} bytes not completed", len);
            return Err(Error::Timeout);
        }
        let actual = done.actual.load(Ordering::Acquire);
        if !transmit {
            for_each_range(runs, offset, len, |va, n| {
                cpu::dcache_clean_inval_poc(va, n)
            });
        }
        if let Some(f) = frag {
            if actual != u32::MAX {
                self.copy_fragments(f, runs, offset, actual as usize);
            }
            self.fragments.lock().push(f);
        }
        if actual == u32::MAX {
            return Err(Error::Refused);
        }
        Ok(actual as usize)
    }

    /// Copies a receive's partial first and last cache lines from fragment `f`.
    fn copy_fragments(&self, f: u8, runs: &[(PhysAddr, usize)], offset: usize, actual: usize) {
        let frag = self.shm + TOTAL_SLOTS * SLOT_SIZE + f as usize * FRAGMENT_SIZE;
        let head = ((CACHE_LINE - offset % CACHE_LINE) % CACHE_LINE).min(actual);
        let tail = (offset + actual) % CACHE_LINE;
        let put = |at: usize, src: usize, n: usize| {
            for_each_range(runs, at, n, |va, k| {
                // SAFETY: `src..src + n` is inside the fragment buffer (two cache lines of the
                // uncached shared memory); `va` is the buffer's own memory, `k <= n`.
                unsafe { core::ptr::copy_nonoverlapping(src as *const u8, va as *mut u8, k) };
            });
        };
        if head > 0 {
            put(offset, frag, head);
        }
        if head < actual && tail > 0 {
            put(offset + actual - tail, frag + CACHE_LINE, tail);
        }
    }
}

/// Calls `f(direct-map address, length)` for the parts of `[offset, offset + len)` of the
/// buffer described by `runs`.
fn for_each_range(
    runs: &[(PhysAddr, usize)],
    offset: usize,
    len: usize,
    mut f: impl FnMut(usize, usize),
) {
    let mut skip = offset;
    let mut left = len;
    for &(pa, pages) in runs {
        let bytes = pages * PAGE_SIZE;
        if skip >= bytes {
            skip -= bytes;
            continue;
        }
        let n = (bytes - skip).min(left);
        f(pa.to_virt().as_usize() + skip, n);
        left -= n;
        skip = 0;
        if left == 0 {
            break;
        }
    }
}

/// The bus address the VideoCore uses for RAM at `pa` (the uncached alias).
pub(crate) fn dma_bus(pa: u64) -> Option<u32> {
    let fdt = dtb::get();
    let node = vchiq_node(fdt)?;
    dtb::dma_address(fdt, &node, pa).and_then(|b| u32::try_from(b).ok())
}

/// The VCHIQ doorbells: the Pi 2/3's (`brcm,bcm2835-vchiq`, `brcm,bcm2836-vchiq`) or the
/// Pi 4's (`brcm,bcm2711-vchiq`: the same doorbells; its slots and fragments below the 1 GiB
/// the VideoCore's 32-bit view reaches, `mm::dma`; bulk pagelists in 36-bit form).
fn vchiq_node<'a>(fdt: &'a vibe_fdt::Fdt<'a>) -> Option<dtb::Node<'a>> {
    [
        "brcm,bcm2835-vchiq",
        "brcm,bcm2836-vchiq",
        "brcm,bcm2711-vchiq",
    ]
    .iter()
    .find_map(|c| fdt.find_available(c).next())
}

fn doorbell_irq(_intid: u32, _ctx: usize) {
    if let Some(v) = get()
        && v.regs.read32(BELL0) & BELL_ACTIVE != 0
    {
        v.doorbell.set();
    }
}

/// Late-init stage `vchiq`: starts VCHIQ on a Raspberry Pi (a `brcm,bcm2835-vchiq` node), unless
/// `vchiq=off`.
pub fn init() {
    if bootargs::value("vchiq") == Some("off") || !mbox::available() {
        return;
    }
    let fdt = dtb::get();
    let Some(node) = vchiq_node(fdt) else {
        return;
    };
    let (Some((reg_pa, _)), Some(spec)) = (
        fdt.translate_reg(&node).next(),
        dtb::irq_spec(fdt, &node, 0),
    ) else {
        warn!("vchiq: node without reg or interrupt");
        return;
    };
    let Ok(regs) = crate::mm::ioremap(reg_pa as usize, 0x40) else {
        warn!("vchiq: cannot map the doorbells");
        return;
    };
    // Slots and fragments, mapped uncached (the VideoCore does not see our caches).
    let bytes = TOTAL_SLOTS * SLOT_SIZE + FRAGMENTS * FRAGMENT_SIZE;
    let pages = bytes.div_ceil(PAGE_SIZE);
    let Some(mem) = PhysPages::zeroed_dma(pages) else {
        warn!("vchiq: no memory for the slots");
        return;
    };
    // Nothing of these pages may be left dirty in the cache (written back over the VideoCore's
    // writes later).
    cpu::dcache_clean_inval_poc(mem.as_mut_ptr() as usize, pages * PAGE_SIZE);
    let Some(va) = vm::vmap_reserve(pages * PAGE_SIZE) else {
        warn!("vchiq: no address space for the slots");
        return;
    };
    if kernel_space()
        .map(
            va,
            mem.pa(),
            pages * PAGE_SIZE,
            MapFlags::RW | MapFlags::UNCACHED,
        )
        .is_err()
    {
        warn!("vchiq: cannot map the slots");
        return;
    }
    let Some(bus) = dtb::dma_address(fdt, &node, mem.pa().as_usize() as u64)
        .and_then(|b| u32::try_from(b).ok())
    else {
        warn!("vchiq: no bus address for the slots");
        return;
    };
    let (_pa, _count) = mem.leak();
    let v: &'static Vchiq = crate::drivers::virtio::leak(Vchiq {
        addr36: node.is_compatible("brcm,bcm2711-vchiq"),
        shm: va.as_usize(),
        shm_bus: bus,
        regs,
        rx_pos: Mutex::new(0),
        tx: Mutex::new(Tx { pos: 0, slot: 0 }),
        slots_available: AtomicU32::new(0),
        slot_freed: Event::new(),
        doorbell: Event::new(),
        connected: Event::new(),
        services: SpinLock::new(Vec::new()),
        next_port: AtomicU32::new(1),
        fragments: SpinLock::new(Vec::new()),
        bulk_lock: Mutex::new(()),
    });
    v.init_slots();
    let _ = VCHIQ.set(v);
    if irq::register_spec(spec, doorbell_irq, 0).is_err() {
        warn!("vchiq: doorbell interrupt {} taken", spec.intid);
        return;
    }
    if sched::spawn("vchiq", move || v.run()).is_err() {
        warn!("vchiq: cannot start its thread");
        return;
    }
    // Hand the slots to the firmware: it answers 0 when it accepted them.
    let mut msg = [0u32; 8];
    let r = mbox::build(&mut msg, &[(TAG_VCHIQ_INIT, &[bus])])
        .and_then(|n| mbox::property(&mut msg[..n]).map(|_| n))
        .ok()
        .and_then(|n| mbox::find(&msg[..n], TAG_VCHIQ_INIT).and_then(|w| w.first().copied()));
    if r != Some(0) {
        warn!("vchiq: the firmware refused the slots ({:?})", r);
        return;
    }
    if v.queue(make_msg(MSG_CONNECT, 0, 0), &[]).is_err() || !v.connected.wait_timeout(CONNECT_WAIT)
    {
        warn!(
            "vchiq: no CONNECT from the firmware (its state initialised: {})",
            v.r32(SZ_MASTER + SS_INITIALISED)
        );
        return;
    }
    info!(
        "vchiq: connected (slots at bus {:#x}, {} KiB, version {})",
        bus,
        bytes / 1024,
        v.r32(SZ_VERSION) & 0xffff
    );
    crate::hwinfo::set("videocore.vchiq", "connected");
    if bootargs::has("vchiqtest") {
        self_test(v);
    }
}

/// `vchiqtest`: opens the MMAL service and asks its version (a full message round trip).
fn self_test(v: &Vchiq) {
    const MMAL_MAGIC: u32 = u32::from_le_bytes(*b"mmal");
    const MMAL_GET_VERSION: u32 = 3;
    let s = match v.open(fourcc(*b"mmal"), 15, 10) {
        Ok(s) => s,
        Err(e) => {
            warn!("vchiq: opening mmal failed: {:?}", e);
            return;
        }
    };
    info!(
        "vchiq: mmal open (port {} -> {})",
        s.localport,
        s.remoteport.load(Ordering::Acquire)
    );
    let mut m = [0u8; 24 + 16];
    m[0..4].copy_from_slice(&MMAL_MAGIC.to_le_bytes());
    m[4..8].copy_from_slice(&MMAL_GET_VERSION.to_le_bytes());
    m[12..16].copy_from_slice(&1u32.to_le_bytes());
    if let Err(e) = v.send(&s, &m) {
        warn!("vchiq: sending to mmal failed: {:?}", e);
        return;
    }
    match s.recv_timeout(Duration::from_secs(2)) {
        Some(r) if r.len() >= 24 + 16 => {
            let w = |i: usize| u32::from_le_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);
            info!(
                "vchiq: mmal answered: type {}, status {}, version {}.{} (minimum {})",
                w(4),
                w(16),
                w(28),
                w(32),
                w(36)
            );
        }
        Some(r) => info!("vchiq: mmal answered {} bytes: {:x?}", r.len(), r),
        None => warn!("vchiq: no answer from mmal"),
    }
    v.close(&s);
}

crate::ktest!(
    fn vchiq_layout_and_encodings() {
        assert_eq!(fourcc(*b"mmal"), 0x6d6d_616c);
        assert_eq!(make_msg(MSG_DATA, 3, 0x456), 0x0500_3456);
        assert_eq!(
            (stride(0), stride(1), stride(8), stride(9)),
            (8, 16, 16, 24)
        );
        assert_eq!(SZ_SLAVE, 404);
    }
);
