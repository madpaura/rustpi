//! I2C buses, SPI buses and PWM channels for programs (`I2C_OPEN`, `SPI_OPEN`, `PWM_OPEN`): each
//! holds its header pins (switched to the controller's function) until its last handle goes;
//! then the pins are inputs again, and a PWM channel stops.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use vibe_abi::obj;

use super::SignalState;

use super::{KernelObject, new_koid};
use crate::drivers::{bcm2835_gpio as gpio, bcm2835_pwm as pwm};

/// PWM channel 0's and 1's pins.
pub const PWM_PINS: [u32; 2] = [18, 19];

pub struct I2cBus {
    koid: u64,
    pub hz: AtomicU32,
    /// The bus number (1, or 3..=6 on the Pi 4).
    pub bus: u8,
    pins: [u32; 2],
}

impl I2cBus {
    /// The caller has taken `pins` (`gpio::take_for_bus`).
    pub fn new(bus: u8, pins: [u32; 2]) -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), hz: AtomicU32::new(100_000), bus, pins })
    }
}

impl Drop for I2cBus {
    fn drop(&mut self) {
        gpio::give_back(&self.pins);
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
    /// The bus number (0, or 3..=6 on the Pi 4).
    pub bus: u8,
    /// Every pin taken: the controller's and GPIO chip selects.
    pins: Vec<u32>,
}

impl SpiBus {
    /// The caller has taken `pins`.
    pub fn new(bus: u8, pins: Vec<u32>) -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), hz: AtomicU32::new(1_000_000), mode: AtomicU32::new(0), bus, pins })
    }
    pub fn hz(&self) -> u32 {
        self.hz.load(Ordering::Acquire)
    }
}

impl Drop for SpiBus {
    fn drop(&mut self) {
        gpio::give_back(&self.pins);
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
    /// Header pins it holds (none for a USB adapter): given back at the end.
    pins: Vec<u32>,
}

impl UartPort {
    /// The caller has taken `port` and `pins`; it starts it.
    pub fn new(port: &'static dyn crate::drivers::serial::SerialPort, pins: &[u32]) -> Arc<Self> {
        Arc::new(Self { koid: new_koid(), signals: SignalState::new(0), port, pins: pins.to_vec() })
    }
}

impl Drop for UartPort {
    fn drop(&mut self) {
        self.port.stop();
        gpio::give_back(&self.pins);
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
