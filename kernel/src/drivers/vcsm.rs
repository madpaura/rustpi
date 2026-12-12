//! VideoCore shared memory (the firmware's `SMEM` VCHIQ service): RAM the GPU firmware may
//! use, "imported" by its bus address and size, named afterwards by a firmware handle — what
//! MMAL's zero-copy buffers take instead of bulk transfers. The video decoder then writes its
//! pictures straight into such RAM, which the display hardware can scan out.
//!
//! Only the kernel imports: userspace asks for a buffer ([`alloc`]) and gets a VMO over freshly
//! allocated, physically contiguous pages plus their firmware handle, never a way to point the
//! GPU at memory of its choosing. The pages are freed only once the firmware says it released
//! them (`RELEASED`), so a GPU still writing never writes into reused memory.
//!
//! Messages: an 8-byte header (type, transaction id) and a body; replies are the body alone,
//! starting with the transaction id. The firmware's own messages carry the top bit in that word
//! (released buffers, requests for memory — refused here).

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use crate::arch::cpu;
use crate::drivers::vchiq::{self, Service, fourcc};
use crate::mm::frame::PhysPages;
use crate::mm::{PAGE_SIZE, PhysAddr};
use crate::object::vmo::PageSource;
use crate::sync::{Mutex, SpinLock};
use crate::time::Instant;
use crate::{info, warn};

const MSG_IMPORT: u32 = 8;
const MSG_FREE: u32 = 4;
const MSG_CLIENT_VERSION: u32 = 9;
const MSG_VC_MEM_REQUEST_REPLY: u32 = 10;
const MSG_RELEASED: u32 = 11;
const MSG_VC_MEM_REQUEST: u32 = 12;
const PROTOCOL_VERSION: u32 = 2;
/// Non-cached: the firmware writes through its uncached alias.
const ALLOC_NON_CACHED: u32 = 1;
const ASYNC: u32 = 0x8000_0000;
/// The largest buffer handed out (a 4K I420 picture).
pub const MAX_BUFFER: usize = 16 << 20;

/// A buffer the firmware may use: contiguous pages, their firmware handle.
pub struct VcBuffer {
    pages: SpinLock<Option<PhysPages>>,
    base: PhysAddr,
    count: usize,
    pub vc_handle: u32,
    kernel_id: u32,
    pub bus: u32,
}

impl VcBuffer {
    pub fn phys_base(&self) -> PhysAddr {
        self.base
    }

    pub fn size(&self) -> usize {
        self.count * PAGE_SIZE
    }
}

impl PageSource for VcBuffer {
    fn page(&self, idx: usize) -> PhysAddr {
        self.base
            .add(idx.min(self.count.saturating_sub(1)) * PAGE_SIZE)
    }
}

impl Drop for VcBuffer {
    fn drop(&mut self) {
        // The firmware may still hold the pages: they go back only when it says RELEASED.
        if let Some(p) = self.pages.lock().take() {
            if let Some(s) = state() {
                s.release(self.vc_handle, self.kernel_id, p);
            } else {
                core::mem::forget(p);
            }
        }
    }
}

struct Vcsm {
    svc: Arc<Service>,
    trans: AtomicU32,
    next_id: AtomicU32,
    /// One request at a time.
    lock: Mutex<()>,
    /// Pages waiting for the firmware's RELEASED, by kernel id.
    releasing: SpinLock<Vec<(u32, PhysPages)>>,
    /// Buffers alive (by the koid of the VMO over them) for lookups from other objects.
    live: SpinLock<Vec<(u64, alloc::sync::Weak<VcBuffer>)>>,
}

static STATE: crate::sync::Once<Vcsm> = crate::sync::Once::new();
static OPENING: Mutex<()> = Mutex::new(());

fn state() -> Option<&'static Vcsm> {
    STATE.get()
}

/// Opens the service on first use.
fn get() -> Option<&'static Vcsm> {
    if let Some(s) = STATE.get() {
        return Some(s);
    }
    let _g = OPENING.lock();
    if let Some(s) = STATE.get() {
        return Some(s);
    }
    let v = vchiq::get()?;
    let svc = match v.open(fourcc(*b"SMEM"), 1, 0) {
        Ok(s) => s,
        Err(e) => {
            warn!("vcsm: cannot open the shared memory service: {:?}", e);
            return None;
        }
    };
    let s = Vcsm {
        svc,
        trans: AtomicU32::new(0),
        next_id: AtomicU32::new(1),
        lock: Mutex::new(()),
        releasing: SpinLock::new(Vec::new()),
        live: SpinLock::new(Vec::new()),
    };
    let _ = s.send(MSG_CLIENT_VERSION, &PROTOCOL_VERSION.to_le_bytes());
    info!("vcsm: shared memory service open");
    let _ = STATE.set(s);
    STATE.get()
}

fn le(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

impl Vcsm {
    /// Sends a message; returns its transaction id.
    fn send(&self, kind: u32, body: &[u8]) -> Result<u32, vchiq::Error> {
        let id = self.trans.fetch_add(1, Ordering::Relaxed).wrapping_add(1) & !ASYNC;
        let mut m = Vec::with_capacity(8 + body.len());
        m.extend_from_slice(&kind.to_le_bytes());
        m.extend_from_slice(&id.to_le_bytes());
        m.extend_from_slice(body);
        vchiq::get()
            .ok_or(vchiq::Error::Absent)?
            .send(&self.svc, &m)?;
        Ok(id)
    }

    /// Handles everything the firmware sent; returns the reply to `want`, if it came.
    fn drain(&self, want: Option<u32>) -> Option<Vec<u8>> {
        let mut found = None;
        let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
        while let Some(m) = self.svc.recv() {
            pending.push_back(m);
        }
        for m in pending {
            let first = le(&m, 0);
            if first & ASYNC == 0 {
                if Some(first) == want {
                    found = Some(m);
                }
                continue;
            }
            match first & !ASYNC {
                MSG_RELEASED => {
                    // cmd, addr, size, kernel id, firmware handle.
                    let id = le(&m, 12);
                    let mut r = self.releasing.lock();
                    if let Some(i) = r.iter().position(|(k, _)| *k == id) {
                        let (_, pages) = r.swap_remove(i);
                        drop(r);
                        drop(pages);
                    }
                }
                MSG_VC_MEM_REQUEST => {
                    // cmd, transaction, size, align, name, handle: refused (address 0).
                    let tid = le(&m, 4);
                    let mut body = [0u8; 12];
                    body[..4].copy_from_slice(&tid.to_le_bytes());
                    let _ = self.send(MSG_VC_MEM_REQUEST_REPLY, &body);
                    warn!(
                        "vcsm: the firmware asked for {} bytes of memory: refused",
                        le(&m, 8)
                    );
                }
                _ => {}
            }
        }
        found
    }

    fn release(&self, vc_handle: u32, kernel_id: u32, pages: PhysPages) {
        let _g = self.lock.lock();
        self.drain(None);
        self.releasing.lock().push((kernel_id, pages));
        let mut body = [0u8; 8];
        body[..4].copy_from_slice(&vc_handle.to_le_bytes());
        let _ = self.send(MSG_FREE, &body);
        self.live.lock().retain(|(_, w)| w.strong_count() > 0);
    }
}

/// A buffer of at least `size` bytes the firmware can write and read, imported under `name`
/// (for its logs). `None` if there is no VideoCore, no memory, or the firmware refused.
pub fn alloc(size: usize, name: &str) -> Option<Arc<VcBuffer>> {
    if size == 0 || size > MAX_BUFFER {
        return None;
    }
    let s = get()?;
    let count = size.div_ceil(PAGE_SIZE);
    let pages = PhysPages::zeroed_dma(count)?;
    // Nothing of these pages may sit dirty in the cache (written back over the firmware's
    // writes later).
    cpu::dcache_clean_inval_poc(pages.as_mut_ptr() as usize, count * PAGE_SIZE);
    let base = pages.pa();
    let bus = vchiq::dma_bus(base.as_usize() as u64)?;
    let kernel_id = s.next_id.fetch_add(1, Ordering::Relaxed);
    let _g = s.lock.lock();
    s.drain(None);
    let mut body = Vec::with_capacity(52);
    for w in [
        ALLOC_NON_CACHED,
        bus,
        (count * PAGE_SIZE) as u32,
        kernel_id,
        1,
    ] {
        body.extend_from_slice(&w.to_le_bytes());
    }
    let mut n = [0u8; 32];
    let l = name.len().min(31);
    n[..l].copy_from_slice(&name.as_bytes()[..l]);
    body.extend_from_slice(&n);
    let tid = s.send(MSG_IMPORT, &body).ok()?;
    // The reply: transaction id, firmware handle.
    let deadline = Instant::now() + Duration::from_secs(2);
    let reply = loop {
        if let Some(r) = s.drain(Some(tid)) {
            break r;
        }
        let now = Instant::now();
        if now >= deadline {
            warn!("vcsm: no answer to importing {} bytes", count * PAGE_SIZE);
            core::mem::forget(pages);
            return None;
        }
        s.svc.readable.wait_timeout(deadline - now);
    };
    let vc_handle = le(&reply, 4);
    if vc_handle == 0 {
        warn!("vcsm: the firmware refused {} bytes", count * PAGE_SIZE);
        return None;
    }
    Some(Arc::new(VcBuffer {
        pages: SpinLock::new(Some(pages)),
        base,
        count,
        vc_handle,
        kernel_id,
        bus,
    }))
}

/// Remembers that the VMO with `koid` is over `buf` (for [`lookup`]).
pub fn register(koid: u64, buf: &Arc<VcBuffer>) {
    if let Some(s) = state() {
        let mut l = s.live.lock();
        l.retain(|(_, w)| w.strong_count() > 0);
        l.push((koid, Arc::downgrade(buf)));
    }
}

/// The buffer under the VMO with `koid`, if it is one of ours and alive.
pub fn lookup(koid: u64) -> Option<Arc<VcBuffer>> {
    state()?
        .live
        .lock()
        .iter()
        .find(|(k, _)| *k == koid)
        .and_then(|(_, w)| w.upgrade())
}
