//! What the session needs from the machine: registers, the shared canvas table, contiguous
//! memory, time and the two interrupts. The kernel implements it over the real blocks; the
//! simulated decoder ([`crate::sim`]) implements it for the host tests.

use crate::canvas::Entry;
use crate::regs::Reg;

/// The clock gates the decoder needs on (HHI_GCLK_MPEG1 bit 25, HHI_GCLK_MPEG0 bit 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Parser,
    Dos,
}

/// Interrupts seen since the last [`Io::wait_irq`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Irqs {
    /// The parser found a packet's tail (its status was acknowledged by the handler).
    pub parser: bool,
    /// Mailbox interrupts (each acknowledged by the handler with ASSIST_MBOX1_CLR_REG = 1).
    pub mailbox: u32,
}

impl Irqs {
    pub const fn any(&self) -> bool {
        self.parser || self.mailbox != 0
    }
}

pub trait Io {
    fn read(&mut self, r: Reg) -> u32;
    fn write(&mut self, r: Reg, v: u32);
    /// Read-modify-write: clears `clear`, sets `set`; atomic against other users of the block
    /// (the power registers are shared by every domain). Returns the value written.
    fn modify(&mut self, r: Reg, clear: u32, set: u32) -> u32;
    /// Switches a clock gate; whether it was on before.
    fn gate(&mut self, g: Gate, on: bool) -> bool;
    /// One reset pulse of the parser (RESET_PARSER).
    fn reset_parser(&mut self);
    /// Programs canvas entry `index` (one of the decoder's, [`crate::canvas::FIRST`] or above).
    fn canvas(&mut self, index: u8, e: Entry);

    /// `size` bytes of physically contiguous memory below 4 GiB, aligned to `align` (a power of
    /// two, at most 64 KiB); its physical address.
    fn alloc(&mut self, size: u32, align: u32) -> Option<u32>;
    fn free(&mut self, pa: u32, size: u32);
    /// The CPU writes `data` at `pa`, then cleans it to the point of coherency (the decoder
    /// does not snoop the CPU's caches).
    fn mem_write(&mut self, pa: u32, data: &[u8]);
    /// Fills `[pa, pa + len)` with `byte`, then cleans and invalidates it: from then on only
    /// the device writes it until the CPU reads it with [`Io::mem_read`].
    fn mem_fill(&mut self, pa: u32, len: u32, byte: u8);
    /// Invalidates `[pa, pa + out.len())`, then copies it out (what the device wrote).
    fn mem_read(&mut self, pa: u32, out: &mut [u8]);

    /// Sleeps (the kernel schedules; never a busy wait).
    fn sleep_us(&mut self, us: u32);
    /// A monotonic clock.
    fn now_us(&mut self) -> u64;
    /// Waits up to `timeout_us` for an interrupt; returns what came (at once if something
    /// already did). The handlers have acknowledged them.
    fn wait_irq(&mut self, timeout_us: u64) -> Irqs;

    /// A protocol event, for a trace log while bringing a board up (default: nothing).
    fn trace(&mut self, _what: &'static str, _a: u32, _b: u32) {}
}
