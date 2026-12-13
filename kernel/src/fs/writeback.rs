//! Background write-back: one kernel thread (`fs-sync`) commits each mounted disk volume a
//! while after its first unsynced change (vibe-fs: [`super::disk::SYNC_DELAY_NS`]; FAT on
//! removable media: [`super::fat::SYNC_DELAY_NS`]), and processes the deferred closes of
//! dropped files.
//!
//! Event driven: while every volume is clean the thread is blocked on a wait queue with no
//! timer armed (an idle system takes no wakeups). A volume arms its deadline on the first
//! change after a commit and kicks the thread; the thread sleeps until the earliest deadline
//! (a new deadline is never earlier than an armed one, since the delay is constant).

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::sync::{Once, SpinLock, WaitQueue};
use crate::time::{self, Instant};
use crate::{sched, warn};

/// A volume the thread commits.
pub trait Committer: Send + Sync {
    /// Absolute time (ns) of the next commit, 0 when clean.
    fn due(&self) -> u64;
    fn has_pending_closes(&self) -> bool {
        false
    }
    /// Processes deferred closes (thread context, may block).
    fn drain(&self) {}
    fn commit(&self, background: bool) -> crate::object::KResult<()>;
}

static VOLUMES: SpinLock<Vec<Weak<dyn Committer>>> = SpinLock::new(Vec::new());
static KICK: AtomicBool = AtomicBool::new(false);
static WAKE: WaitQueue = WaitQueue::new();
static STARTED: Once<()> = Once::new();

/// Adds a volume to the background commit set (starts the thread on first use).
pub fn register<T: Committer + 'static>(fs: &Arc<T>) {
    let fs: Arc<dyn Committer> = fs.clone();
    VOLUMES.lock().push(Arc::downgrade(&fs));
    if STARTED.get().is_none() && STARTED.set(()).is_ok() {
        match sched::spawn("fs-sync", worker) {
            Ok(_) => {}
            Err(_) => warn!("fs: cannot start the write-back thread; only explicit syncs commit"),
        }
    }
}

/// Something changed (a deadline was armed or a close was queued). Never blocks.
pub fn kick() {
    KICK.store(true, Ordering::Release);
    WAKE.wake_all();
}

fn volumes() -> Vec<Arc<dyn Committer>> {
    let mut v = VOLUMES.lock();
    v.retain(|w| w.strong_count() > 0);
    v.iter().filter_map(|w| w.upgrade()).collect()
}

fn worker() {
    loop {
        let mut next: Option<u64> = None;
        for fs in volumes() {
            if fs.has_pending_closes() {
                fs.drain();
            }
            let due = fs.due();
            if due == 0 {
                continue;
            }
            if due <= time::now_ns() {
                if let Err(e) = fs.commit(true) {
                    warn!("fs: background commit failed: {:?}", e);
                }
            } else {
                next = Some(next.map_or(due, |n: u64| n.min(due)));
            }
        }
        match next {
            Some(d) => sched::sleep_until(Instant::from_nanos(d)),
            None => WAKE.wait_until(|| KICK.swap(false, Ordering::AcqRel)),
        }
    }
}
