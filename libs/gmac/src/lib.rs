//! Synopsys DesignWare GMAC 3.70a (the "dwmac1000" family) with normal descriptors, the Amlogic
//! G12A/SM1 glue in front of it, and a Realtek RTL8211F gigabit PHY behind it: everything a driver
//! needs that touches no hardware (pure library, no syscalls, host-tested).
//!
//! The facts are `docs/bpi-m5-net-mmc.md` Part A (section numbers below are that document's):
//!
//! * [`regs`]: register offsets and bits of the MAC (A.5), the DMA (A.6), the glue's PRG_ETH0/1
//!   (A.2) and the MDIO multiplexer (A.4), and builders for every value a driver writes, each
//!   checked against the fact sheet's literal (MAC configuration `0x0061_0800` at 1000 full,
//!   PRG_ETH0 `0x0000_1601`, operation mode `0x0220_0004`...). Decoders for what is read back
//!   (version, hardware feature register, DMA status) for the boot log.
//! * [`desc`]: the normal 4-word descriptors (A.7): TX/RX control words, TX status, RX status
//!   classified into a good frame (length without FCS) or one error kind.
//! * [`ring`]: ring-mode bookkeeping over any descriptor memory ([`ring::DescMem`]): which slot is
//!   next, who owns what, wrap, reclaim, and the order of the OWN write.
//! * [`phy`]: clause-22 registers, the RTL8211F's pages and registers (A.10), its set-up as a list
//!   of MDIO operations, and link/speed/duplex from the PHY-specific status register and from the
//!   generic registers.
//!
//! Everything is total: any register value decodes to something, nothing panics on hardware
//! input, nothing allocates (usable in interrupt context).
#![no_std]
#![forbid(unsafe_code)]

pub mod desc;
pub mod phy;
pub mod regs;
pub mod ring;

#[cfg(test)]
mod tests;
