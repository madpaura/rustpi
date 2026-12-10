//! A serial port for programs (`UART_OPEN`): the header's mini UART
//! ([`super::bcm2835_uart1`], port 0) or a USB serial adapter ([`super::usb::serial`], ports 1
//! and up). The `UartPort` object holds one and forwards the syscalls to it.

use crate::object::SignalState;

pub trait SerialPort: Sync {
    /// Starts the port at `baud`, 8N1, receiving; `READABLE`/`WRITABLE` go to `watcher` until
    /// [`stop`](Self::stop). Returns the actual baud. Thread context.
    fn start(&self, baud: u32, watcher: &SignalState) -> u32;
    /// Returns the actual baud.
    fn set_baud(&self, baud: u32) -> u32;
    /// Received bytes into `out`; how many.
    fn read(&self, out: &mut [u8]) -> usize;
    /// Queues bytes to send; how many fit.
    fn write(&self, data: &[u8]) -> usize;
    /// Bytes not yet on the wire.
    fn pending(&self) -> usize;
    /// Stops it (the owner is going away) and lets it be opened again.
    fn stop(&self);
    /// The device went away (an adapter unplugged): every call fails with `PEER_CLOSED`.
    fn gone(&self) -> bool {
        false
    }
}
