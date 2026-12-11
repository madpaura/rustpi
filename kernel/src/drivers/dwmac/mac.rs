//! The MAC and DMA set-up sequences and MDIO, through [`Io`] by physical address (recorded by
//! the self-tests, compared with `docs/bpi-m5-net-mmc.md` A.8's recommended order and A.13's
//! checklist values). The frame path does not come here: it uses the mapped registers directly.

use alloc::format;

use vibe_gmac::phy::{self, Mdio};
use vibe_gmac::regs::{self, Speed, dma, mac};

use crate::drivers::meson_usb::{Fail, Io};

/// MDIO busy wait: this many checks, this far apart (10 ms in all, Linux's bound).
pub const MDIO_TRIES: u32 = 500;
pub const MDIO_STEP_US: u32 = 20;
/// DMA software reset wait (Linux: every 10 ms, 200 ms in all).
pub const RESET_TRIES: u32 = 20;
pub const RESET_STEP_US: u32 = 10_000;
/// Wait for both DMA processes to stop before the reset (best effort).
pub const STOP_TRIES: u32 = 10;
pub const STOP_STEP_US: u32 = 1000;
/// BMCR soft reset wait (when there is no reset line).
pub const PHY_RESET_TRIES: u32 = 50;
pub const PHY_RESET_STEP_US: u32 = 10_000;

/// One PHY on the MAC's MDIO bus, as [`phy::Mdio`].
pub struct Bus<'a> {
    pub io: &'a mut dyn Io,
    /// GMAC base (physical).
    pub base: u64,
    pub phy: u8,
    pub cr: u32,
    /// Log every access (`debug` boot argument, set-up only).
    pub trace: bool,
}

impl Bus<'_> {
    fn wait_idle(&mut self, what: &str) -> Result<(), Fail> {
        let a = self.base + mac::GMII_ADDR as u64;
        for i in 0..=MDIO_TRIES {
            if self.io.read(a) & mac::GMII_BUSY == 0 {
                return Ok(());
            }
            if i < MDIO_TRIES {
                self.io.delay_us(MDIO_STEP_US);
            }
        }
        Err(Fail::new(
            "mdio",
            format!(
                "{}: GMII busy did not clear within {} us (GMII Address {:#010x})",
                what,
                MDIO_TRIES * MDIO_STEP_US,
                self.io.read(a)
            ),
        ))
    }
}

impl Mdio for Bus<'_> {
    type Error = Fail;

    fn read(&mut self, reg: u8) -> Result<u16, Fail> {
        self.wait_idle("before a read")?;
        let w = regs::mdio_addr(self.phy, reg, self.cr, false);
        self.io.write(self.base + mac::GMII_ADDR as u64, w);
        self.wait_idle("read")?;
        let v = self.io.read(self.base + mac::GMII_DATA as u64) as u16;
        if self.trace {
            crate::debug!("dwmac: mdio read  phy {} reg {:#04x} = {:#06x}", self.phy, reg, v);
        }
        Ok(v)
    }

    fn write(&mut self, reg: u8, v: u16) -> Result<(), Fail> {
        self.wait_idle("before a write")?;
        self.io.write(self.base + mac::GMII_DATA as u64, v as u32);
        let w = regs::mdio_addr(self.phy, reg, self.cr, true);
        self.io.write(self.base + mac::GMII_ADDR as u64, w);
        self.wait_idle("write")?;
        if self.trace {
            crate::debug!("dwmac: mdio write phy {} reg {:#04x} = {:#06x}", self.phy, reg, v);
        }
        Ok(())
    }
}

/// BMCR soft reset (only without a hardware reset line), waited for.
pub fn phy_soft_reset(bus: &mut Bus<'_>) -> Result<(), Fail> {
    bus.write(phy::PAGE, 0)?;
    bus.write(phy::BMCR, phy::BMCR_RESET)?;
    for _ in 0..PHY_RESET_TRIES {
        bus.io.delay_us(PHY_RESET_STEP_US);
        let v = bus.read(phy::BMCR)?;
        if v & phy::BMCR_RESET == 0 {
            return Ok(());
        }
    }
    Err(Fail::new(
        "phy reset",
        format!(
            "BMCR reset bit still set after {} ms",
            PHY_RESET_TRIES * PHY_RESET_STEP_US / 1000
        ),
    ))
}

/// What the DMA looked like before it was stopped and reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Before {
    pub config: u32,
    pub op_mode: u32,
    pub status: u32,
    pub bus_mode: u32,
    /// Both processes reported stopped before the reset.
    pub stopped: bool,
    /// How long the software reset took (us of waiting).
    pub reset_us: u32,
}

/// Stops whatever the firmware left running (MAC RE/TE, DMA SR/ST; U-Boot halts both, but
/// make sure), waits for both DMA processes to stop, then the DMA software reset (A.6),
/// bounded. U-Boot clears PS first for RGMII. The reset needs the PHY's RX clock.
pub fn stop_and_reset(io: &mut dyn Io, base: u64) -> Result<Before, Fail> {
    let r = |off: usize| base + off as u64;
    let mut b = Before {
        config: io.read(r(mac::CONFIG)),
        op_mode: io.read(r(dma::OP_MODE)),
        status: io.read(r(dma::STATUS)),
        bus_mode: io.read(r(dma::BUS_MODE)),
        ..Before::default()
    };
    io.write(r(dma::INT_EN), 0);
    io.write(r(mac::CONFIG), b.config & !(mac::RE | mac::TE | mac::PS));
    io.write(r(dma::OP_MODE), b.op_mode & !(dma::OP_SR | dma::OP_ST));
    for i in 0..=STOP_TRIES {
        if regs::dma_stopped(io.read(r(dma::STATUS))) {
            b.stopped = true;
            break;
        }
        if i < STOP_TRIES {
            io.delay_us(STOP_STEP_US);
        }
    }
    io.write(r(dma::BUS_MODE), b.bus_mode | dma::BUS_SWR);
    for i in 0..=RESET_TRIES {
        if io.read(r(dma::BUS_MODE)) & dma::BUS_SWR == 0 {
            b.reset_us = i * RESET_STEP_US;
            return Ok(b);
        }
        if i < RESET_TRIES {
            io.delay_us(RESET_STEP_US);
        }
    }
    Err(Fail::new(
        "dma reset",
        format!(
            "Bus Mode {:#010x} still has SWR after {} ms (DMA status {:#010x}, MAC debug {:#010x}): the reset needs the PHY's RX clock",
            io.read(r(dma::BUS_MODE)),
            RESET_TRIES * RESET_STEP_US / 1000,
            io.read(r(dma::STATUS)),
            io.read(r(mac::DEBUG))
        ),
    ))
}

/// The values [`program`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program {
    pub rx_list: u32,
    pub tx_list: u32,
    pub mac: [u8; 6],
    pub promiscuous: bool,
    /// DMA Interrupt Enable once running.
    pub int_enable: u32,
}

/// A.8's recommended steps 5 to 9 after the reset: bus mode, interrupts off, descriptor lists,
/// MAC address 0, frame filter, MAC and MMC interrupt masks, MAC configuration (RE/TE off until
/// the link is up), flow control off, operation mode, stale status cleared, receive then
/// transmit started, interrupts on.
pub fn program(io: &mut dyn Io, base: u64, p: &Program) {
    let r = |off: usize| base + off as u64;
    io.write(r(dma::BUS_MODE), regs::BUS_MODE);
    io.write(r(dma::INT_EN), 0);
    io.write(r(dma::RX_LIST), p.rx_list);
    io.write(r(dma::TX_LIST), p.tx_list);
    let (hi, lo) = regs::mac_addr_regs(p.mac);
    io.write(r(mac::ADDR0_HIGH), hi);
    io.write(r(mac::ADDR0_LOW), lo);
    io.write(
        r(mac::FRAME_FILTER),
        if p.promiscuous { mac::FILTER_PR } else { 0 },
    );
    io.write(r(mac::INT_MASK), mac::INT_MASK_ALL);
    io.write(r(mac::MMC_RX_INT_MASK), mac::MMC_MASK_ALL);
    io.write(r(mac::MMC_TX_INT_MASK), mac::MMC_MASK_ALL);
    io.write(r(mac::MMC_RX_IPC_INT_MASK), mac::MMC_MASK_ALL);
    io.write(r(mac::CONFIG), mac::CORE_INIT);
    io.write(r(mac::FLOW_CTRL), 0);
    io.write(r(dma::OP_MODE), regs::OP_MODE);
    // Stale MAC-block interrupt sources are cleared by reading them (RGMII status, PMT), the
    // DMA's by writing ones.
    let _ = io.read(r(mac::RGSMIIIS));
    let _ = io.read(r(mac::PMT));
    io.write(r(dma::STATUS), dma::ST_W1C);
    io.write(r(dma::OP_MODE), regs::OP_MODE | dma::OP_SR);
    io.write(r(dma::OP_MODE), regs::OP_MODE_RUNNING);
    io.write(r(dma::INT_EN), p.int_enable);
}

/// The MAC for a link: configuration for the speed and duplex with RE/TE off, then on (Linux's
/// link down/up). Returns the value written last.
pub fn link_up(io: &mut dyn Io, base: u64, speed: Speed, full: bool) -> u32 {
    let a = base + mac::CONFIG as u64;
    let cfg = regs::mac_config(speed, full);
    io.write(a, cfg);
    let on = regs::mac_enabled(cfg);
    io.write(a, on);
    on
}

/// The link went down: receiver and transmitter off.
pub fn link_down(io: &mut dyn Io, base: u64) -> u32 {
    let a = base + mac::CONFIG as u64;
    let v = io.read(a) & !(mac::RE | mac::TE);
    io.write(a, v);
    v
}
