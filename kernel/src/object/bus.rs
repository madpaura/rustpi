//! I2C buses, SPI buses and PWM channels for programs (`I2C_OPEN`, `SPI_OPEN`, `PWM_OPEN`): each
//! holds its header pins (switched to the controller's function) until its last handle goes;
//! then the pins are inputs again, and a PWM channel stops.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_abi::obj;

use super::SignalState;

use super::{KernelObject, new_koid};
use crate::drivers::{bcm2835_gpio as gpio, bcm2835_pwm as pwm};

/// I2C bus 1's pins: SDA, SCL.
pub const I2C_PINS: [u32; 2] = [2, 3];
/// SPI0's pins: CE1, CE0, MISO, MOSI, SCLK.
pub const SPI_PINS: [u32; 5] = [7, 8, 9, 10, 11];
/// PWM channel 0's and 1's pins.
pub const PWM_PINS: [u32; 2] = [18, 19];

pub struct I2cBus {
    koid: u64,
    pub hz: AtomicU32,
}

impl I2cBus {
    /// The caller has taken the pins (`gpio::take_for_bus`).
    pub fn new() -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), hz: AtomicU32::new(100_000) })
    }
}

impl Drop for I2cBus {
    fn drop(&mut self) {
        gpio::give_back(&I2C_PINS);
    }
}

impl KernelObject for I2cBus {
    fn obj_type(&self) -> u32 {
        obj::I2C_BUS
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}

pub struct SpiBus {
    koid: u64,
    pub hz: AtomicU32,
    /// `bus::SPI_MODE_*` | `bus::SPI_CS_HIGH`.
    pub mode: AtomicU32,
}

impl SpiBus {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), hz: AtomicU32::new(1_000_000), mode: AtomicU32::new(0) })
    }
    pub fn hz(&self) -> u32 {
        self.hz.load(Ordering::Acquire)
    }
}

impl Drop for SpiBus {
    fn drop(&mut self) {
        gpio::give_back(&SPI_PINS);
    }
}

impl KernelObject for SpiBus {
    fn obj_type(&self) -> u32 {
        obj::SPI_BUS
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}

pub struct PwmChannel {
    koid: u64,
    pub ch: u32,
}

impl PwmChannel {
    /// The caller has taken the channel (`pwm::take`) and its pin.
    pub fn new(ch: u32) -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), ch })
    }
}

impl Drop for PwmChannel {
    fn drop(&mut self) {
        pwm::give_back(self.ch);
        gpio::give_back(&[PWM_PINS[self.ch as usize]]);
    }
}

impl KernelObject for PwmChannel {
    fn obj_type(&self) -> u32 {
        obj::PWM
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}

/// The mini UART's pins: TXD, RXD.
pub const UART_PINS: [u32; 2] = [14, 15];

pub struct UartPort {
    koid: u64,
    pub signals: SignalState,
    /// The mini UART (port 0) or a USB serial adapter.
    pub port: &'static dyn crate::drivers::serial::SerialPort,
    /// GPIO 14/15 are ours (the mini UART): given back at the end.
    pins: bool,
}

impl UartPort {
    /// The caller has taken `port` (and, for the mini UART, its pins: `pins`); it starts it.
    pub fn new(port: &'static dyn crate::drivers::serial::SerialPort, pins: bool) -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), signals: SignalState::new(0), port, pins })
    }
}

impl Drop for UartPort {
    fn drop(&mut self) {
        self.port.stop();
        if self.pins {
            gpio::give_back(&UART_PINS);
        }
    }
}

impl KernelObject for UartPort {
    fn obj_type(&self) -> u32 {
        obj::UART
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
