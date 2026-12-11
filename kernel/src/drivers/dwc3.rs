//! Synopsys DWC3 USB controller put into host mode, and the platform bring-up in front of it:
//! the late-init stage `dwc3` ([`init`]) that leaves the xHCI registers live for an xHCI
//! driver, which gets them from [`host`].
//!
//! On a machine whose device tree has an available `snps,dwc3` node with `dr_mode = "host"`
//! (the Banana Pi BPI-M5 / M2 Pro: 0xFF50_0000, SPI 30), the stage
//!
//! 1. when the node's parent is the Amlogic glue (`amlogic,meson-g12a-usb-ctrl`), runs the
//!    glue's bring-up ([`super::meson_usb`]: power domain, clock, resets, U2P ports to host,
//!    both USB2 PHYs, the hub's power and reset pulse);
//! 2. sets the DWC3 core up as Linux's `dwc3_core_init` does for this node
//!    (`docs/bpi-m5-usb.md` section 4.2): identity check, PHY configuration (USB2 PHY suspend
//!    off, as `snps,dis_u2_susphy_quirk` keeps it), the device-side soft reset, GCTL, the frame
//!    length adjustment and park-mode quirk properties the node carries, then the port
//!    capability direction to host;
//! 3. reads the xHCI capability registers (read-only) and logs them, and a moment after the
//!    hub left reset, each root port's PORTSC (a short-lived `dwc3-ports` thread, so boot does
//!    not wait for it).
//!
//! It never starts the controller, never writes an xHCI register, never registers or enables
//! the interrupt (decoded only, for the xHCI driver). Every step logs what it read back; every
//! failure is one warning naming the step, after which the system carries on without USB. On
//! any other machine it returns at once and logs nothing.

use alloc::format;
use core::fmt;
use core::time::Duration;

use vibe_fdt::{Fdt, Node};

use crate::drivers::meson_usb::{self, Fail, Io, Windows, check, update};
use crate::dtb::{self, IrqSpec};
use crate::mm::mmio::MmioRegion;
use crate::sync::Once;
use crate::time::Instant;
use crate::{info, sched, warn};

pub const COMPATIBLE: &str = "snps,dwc3";
/// The xHCI registers: the controller's first 32 KiB (what Linux hands to `xhci-plat`).
pub const XHCI_LEN: usize = 0x8000;
/// The least `reg` size that holds the global and device registers used here.
const MIN_LEN: u64 = 0x1_0000;

// DWC3 global registers, offsets from the controller base (Linux maps them from 0xC100).
const GCTL: u64 = 0xC110;
const GSTS: u64 = 0xC118;
const GUCTL1: u64 = 0xC11C;
const GSNPSID: u64 = 0xC120;
const GHWPARAMS0: u64 = 0xC140;
const GUSB2PHYCFG: u64 = 0xC200;
const GUSB3PIPECTL: u64 = 0xC2C0;
const GFLADJ: u64 = 0xC630;
const DCTL: u64 = 0xC704;

const GCTL_DSBLCLKGTNG: u32 = 1 << 0;
const GCTL_GBLHIBERNATIONEN: u32 = 1 << 1;
const GCTL_DISSCRAMBLE: u32 = 1 << 3;
const GCTL_SCALEDOWN: u32 = 3 << 4;
const GCTL_SOFITPSYNC: u32 = 1 << 10;
const GCTL_PRTCAPDIR: u32 = 3 << 12;
const GCTL_PRTCAP_HOST: u32 = 1 << 12;
const GCTL_U2RSTECN: u32 = 1 << 16;
const GUCTL1_PARKMODE_DISABLE_SS: u32 = 1 << 17;
const GUSB2PHYCFG_SUSPHY: u32 = 1 << 6;
const GUSB2PHYCFG_ENBLSLPM: u32 = 1 << 8;
const GUSB3PIPECTL_SUSPHY: u32 = 1 << 17;
const GUSB3PIPECTL_UX_EXIT_PX: u32 = 1 << 27;
const GFLADJ_30MHZ_MASK: u32 = 0x3F;
const GFLADJ_30MHZ_SDBND_SEL: u32 = 1 << 7;
const DCTL_CSFTRST: u32 = 1 << 30;
const DCTL_RUN_STOP: u32 = 1 << 31;
/// GSNPSID bits 31:16 of a DWC_usb3 core.
const DWC3_ID: u32 = 0x5533;
const REV_190A: u32 = 0x190A;
const REV_210A: u32 = 0x210A;
const REV_250A: u32 = 0x250A;
const REV_300A: u32 = 0x300A;
/// GHWPARAMS0 bits 1:0: host-only core.
const MODE_HOST: u32 = 1;
/// GUSB2PHYCFG/GUSB3PIPECTL instances.
const MAX_PORTS: u32 = 16;
/// The soft reset's wait: this many checks, this far apart (Linux: 1000 x 1 us).
const RESET_TRIES: u32 = 100;
const RESET_STEP_US: u32 = 10;
/// When PORTSC is read after the hub's reset release, and again if no USB 2.0 port sees it.
const PORTS_FIRST_MS: u64 = 250;
const PORTS_AGAIN_MS: u64 = 1500;

/// The node's properties that change what is programmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// `snps,quirk-frame-length-adjustment`.
    pub fladj: Option<u32>,
    /// `snps,parkmode-disable-ss-quirk`.
    pub parkmode_disable_ss: bool,
    /// `snps,dis_u2_susphy_quirk`: the USB2 PHYs are never suspended by the controller.
    pub dis_u2_susphy: bool,
    pub dma_coherent: bool,
}

pub fn config(node: &Node<'_>) -> Result<Config, Fail> {
    let fladj = node.prop_u32("snps,quirk-frame-length-adjustment");
    if let Some(f) = fladj
        && f > GFLADJ_30MHZ_MASK
    {
        return Err(Fail::new(
            "dwc3 properties",
            format!("frame length adjustment {:#x} does not fit 6 bits", f),
        ));
    }
    Ok(Config {
        fladj: fladj.filter(|&f| f != 0),
        parkmode_disable_ss: node.prop("snps,parkmode-disable-ss-quirk").is_some(),
        dis_u2_susphy: node.prop("snps,dis_u2_susphy_quirk").is_some(),
        dma_coherent: node.prop("dma-coherent").is_some(),
    })
}

/// The available host-mode DWC3 node, if any.
pub fn find<'a>(fdt: &'a Fdt<'a>) -> Option<Node<'a>> {
    fdt.find_available(COMPATIBLE)
        .find(|n| n.prop_str("dr_mode") == Some("host"))
}

// ---------------------------------------------------------------------------------------------
// xHCI capability registers (read-only).

/// One xHCI Supported Protocol capability: ports `first..first + count` (1-based).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Protocol {
    pub major: u8,
    pub minor: u8,
    pub first: u8,
    pub count: u8,
}

const MAX_PROTOCOLS: usize = 8;

/// The xHCI capability registers and the extended capabilities that are simple to walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub caplength: u8,
    pub version: u16,
    pub hcsparams1: u32,
    pub hcsparams2: u32,
    pub hccparams1: u32,
    pub dboff: u32,
    pub rtsoff: u32,
    protocols: [Protocol; MAX_PROTOCOLS],
    n_protocols: usize,
    /// A USB Legacy Support capability is present (BIOS/OS ownership; not touched here).
    pub legacy: bool,
    /// The extended capability list ended cleanly (not cut off by the window or a loop).
    pub ext_ok: bool,
}

impl Caps {
    pub fn slots(&self) -> u32 {
        self.hcsparams1 & 0xFF
    }
    pub fn interrupters(&self) -> u32 {
        (self.hcsparams1 >> 8) & 0x7FF
    }
    pub fn ports(&self) -> u32 {
        self.hcsparams1 >> 24
    }
    pub fn ac64(&self) -> bool {
        self.hccparams1 & 1 != 0
    }
    pub fn csz(&self) -> bool {
        self.hccparams1 & (1 << 2) != 0
    }
    pub fn ppc(&self) -> bool {
        self.hccparams1 & (1 << 3) != 0
    }
    pub fn scratchpads(&self) -> u32 {
        ((self.hcsparams2 >> 21) & 0x1F) << 5 | (self.hcsparams2 >> 27)
    }
    pub fn protocols(&self) -> &[Protocol] {
        &self.protocols[..self.n_protocols]
    }
    /// Ports of the USB 2.0 (and older) protocols, as Linux's `dwc3_get_num_ports` counts.
    pub fn usb2_ports(&self) -> u32 {
        self.protocols()
            .iter()
            .filter(|p| p.major <= 2)
            .map(|p| p.count as u32)
            .sum()
    }
    pub fn usb3_ports(&self) -> u32 {
        self.protocols()
            .iter()
            .filter(|p| p.major == 3)
            .map(|p| p.count as u32)
            .sum()
    }
    /// The protocol root port `port` (1-based) belongs to.
    pub fn protocol_of(&self, port: u32) -> Option<&Protocol> {
        self.protocols()
            .iter()
            .find(|p| port >= p.first as u32 && port < p.first as u32 + p.count as u32)
    }
    /// The operational registers' offset in the xHCI window, if the window holds them and
    /// every PORTSC.
    pub fn op_base(&self) -> Option<usize> {
        let op = self.caplength as usize;
        (op >= 0x20
            && op.is_multiple_of(4)
            && op + 0x400 + 0x10 * self.ports() as usize <= XHCI_LEN)
            .then_some(op)
    }
}

/// Reads the capability registers of the xHCI at physical `base` (read-only).
pub fn read_caps(io: &mut dyn Io, base: u64) -> Caps {
    let d0 = io.read(base);
    let hccparams1 = io.read(base + 0x10);
    let mut c = Caps {
        caplength: d0 as u8,
        version: (d0 >> 16) as u16,
        hcsparams1: io.read(base + 0x4),
        hcsparams2: io.read(base + 0x8),
        hccparams1,
        dboff: io.read(base + 0x14),
        rtsoff: io.read(base + 0x18),
        protocols: [Protocol::default(); MAX_PROTOCOLS],
        n_protocols: 0,
        legacy: false,
        ext_ok: false,
    };
    let mut off = (hccparams1 >> 16) as u64 * 4;
    for _ in 0..64 {
        if off == 0 {
            c.ext_ok = true;
            break;
        }
        if off + 12 > XHCI_LEN as u64 {
            break;
        }
        let v = io.read(base + off);
        match v & 0xFF {
            1 => c.legacy = true,
            2 if c.n_protocols < MAX_PROTOCOLS => {
                let d2 = io.read(base + off + 8);
                c.protocols[c.n_protocols] = Protocol {
                    major: (v >> 24) as u8,
                    minor: (v >> 16) as u8,
                    first: d2 as u8,
                    count: (d2 >> 8) as u8,
                };
                c.n_protocols += 1;
            }
            _ => {}
        }
        let next = ((v >> 8) & 0xFF) as u64;
        if next == 0 {
            c.ext_ok = true;
            break;
        }
        off += next * 4;
    }
    c
}

// ---------------------------------------------------------------------------------------------
// The DWC3 core.

/// What the core setup found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Core {
    pub snpsid: u32,
    pub hw: [u32; 8],
    pub usb2_ports: u32,
    pub usb3_ports: u32,
    /// The device-side soft reset was done (not on a host-only core).
    pub soft_reset: bool,
    pub gctl_before: u32,
}

impl Core {
    pub fn revision(&self) -> u32 {
        self.snpsid & 0xFFFF
    }
}

/// A DWC3 revision for the log: `3.00a`.
struct Rev(u32);

impl fmt::Display for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.0;
        let letter = (r & 0xF) as u8;
        write!(f, "{:x}.{:02x}", (r >> 12) & 0xF, (r >> 4) & 0xFF)?;
        if (0xA..=0xF).contains(&letter) {
            write!(f, "{}", (b'a' + letter - 0xA) as char)
        } else {
            write!(f, "({:x})", letter)
        }
    }
}

fn mode_name(hw0: u32) -> &'static str {
    match hw0 & 3 {
        0 => "device-only",
        1 => "host-only",
        2 => "dual-role",
        _ => "unknown mode",
    }
}

/// Linux's `dwc3_core_init` for this node, fact sheet section 4.2 steps 1 to 12 (the GUID
/// write, event buffers and the device-side GUCTL/GUCTL2 bits are left out: nothing in host
/// mode uses them).
pub fn core_init(io: &mut dyn Io, base: u64, cfg: &Config) -> Result<Core, Fail> {
    // 1. Identity and hardware parameters.
    let snpsid = io.read(base + GSNPSID);
    if snpsid >> 16 != DWC3_ID {
        return Err(Fail::new(
            "dwc3 identify",
            format!("GSNPSID {:#010x} is not a DWC_usb3 core", snpsid),
        ));
    }
    let rev = snpsid & 0xFFFF;
    let mut hw = [0u32; 8];
    for (i, h) in hw.iter_mut().enumerate() {
        *h = io.read(base + GHWPARAMS0 + 4 * i as u64);
    }
    // 2. Ports: a host-only core's from the xHCI's protocol capabilities, else one of each.
    let (usb2, usb3) = if hw[0] & 3 == MODE_HOST {
        let c = read_caps(io, base);
        (c.usb2_ports(), c.usb3_ports())
    } else {
        (1, 1)
    };
    if usb2 > MAX_PORTS || usb3 > MAX_PORTS {
        return Err(Fail::new(
            "dwc3 ports",
            format!(
                "{} USB2 / {} USB3 ports: more than the core has",
                usb2, usb3
            ),
        ));
    }
    // 3. PHY setup, before any reset.
    for n in 0..usb3 as u64 {
        update(
            io,
            base + GUSB3PIPECTL + 4 * n,
            GUSB3PIPECTL_UX_EXIT_PX | GUSB3PIPECTL_SUSPHY,
            0,
        );
    }
    for n in 0..usb2 as u64 {
        update(
            io,
            base + GUSB2PHYCFG + 4 * n,
            GUSB2PHYCFG_SUSPHY,
            GUSB2PHYCFG_ENBLSLPM,
        );
    }
    // 4. Device-side soft reset (a host-only core has no device block: the xHCI's HCRST
    // resets the host side).
    let soft_reset = hw[0] & 3 != MODE_HOST;
    if soft_reset {
        update(io, base + DCTL, DCTL_RUN_STOP, DCTL_CSFTRST);
        let mut done = false;
        for _ in 0..RESET_TRIES {
            if io.read(base + DCTL) & DCTL_CSFTRST == 0 {
                done = true;
                break;
            }
            io.delay_us(RESET_STEP_US);
        }
        if !done {
            return Err(Fail::new(
                "dwc3 soft reset",
                format!(
                    "DCTL.CSFTRST still set after {} us (DCTL {:#010x})",
                    RESET_TRIES * RESET_STEP_US,
                    io.read(base + DCTL)
                ),
            ));
        }
    }
    // 6. Global control.
    let gctl_before = io.read(base + GCTL);
    let mut clear = GCTL_SCALEDOWN | GCTL_DISSCRAMBLE;
    let mut set = 0;
    match (hw[1] >> 24) & 3 {
        1 => {
            if (REV_210A..=REV_250A).contains(&rev) {
                set |= GCTL_DSBLCLKGTNG | GCTL_SOFITPSYNC;
            } else {
                clear |= GCTL_DSBLCLKGTNG;
            }
        }
        2 => set |= GCTL_GBLHIBERNATIONEN,
        _ => {}
    }
    if rev < REV_190A {
        set |= GCTL_U2RSTECN;
    }
    update(io, base + GCTL, clear, set);
    // 7. Frame length adjustment (2.50a and later).
    if rev >= REV_250A
        && let Some(f) = cfg.fladj
    {
        let v = io.read(base + GFLADJ);
        if v & GFLADJ_30MHZ_MASK != f {
            io.write(
                base + GFLADJ,
                (v & !GFLADJ_30MHZ_MASK) | GFLADJ_30MHZ_SDBND_SEL | f,
            );
        }
    }
    // 11. Park mode off for SuperSpeed (no effect at USB 2.0; the node asks for it).
    if rev >= REV_250A && cfg.parkmode_disable_ss {
        update(io, base + GUCTL1, 0, GUCTL1_PARKMODE_DISABLE_SS);
    }
    // 12. Port capability direction: host.
    update(io, base + GCTL, GCTL_PRTCAPDIR, GCTL_PRTCAP_HOST);
    check(io, "dwc3 core")?;
    Ok(Core {
        snpsid,
        hw,
        usb2_ports: usb2,
        usb3_ports: usb3,
        soft_reset,
        gctl_before,
    })
}

// ---------------------------------------------------------------------------------------------
// Root port status (read-only).

/// A PORTSC value for the log.
pub struct PortStatus(pub u32);

impl PortStatus {
    pub fn connected(&self) -> bool {
        self.0 & 1 != 0
    }
    pub fn powered(&self) -> bool {
        self.0 & (1 << 9) != 0
    }
}

impl fmt::Display for PortStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.0;
        let pls = match (v >> 5) & 0xF {
            0 => "U0",
            1 => "U1",
            2 => "U2",
            3 => "U3",
            4 => "Disabled",
            5 => "RxDetect",
            6 => "Inactive",
            7 => "Polling",
            8 => "Recovery",
            9 => "HotReset",
            10 => "Compliance",
            11 => "Test",
            15 => "Resume",
            _ => "reserved",
        };
        if self.connected() {
            let speed = match (v >> 10) & 0xF {
                1 => "full speed",
                2 => "low speed",
                3 => "high speed",
                4 => "SuperSpeed",
                5 => "SuperSpeed+",
                _ => "speed unknown",
            };
            write!(f, "CONNECTED, {}, ", speed)?;
        } else {
            f.write_str("nothing connected, ")?;
        }
        write!(
            f,
            "{}, {}, link {}{}{} (PORTSC {:#010x})",
            if self.powered() {
                "powered"
            } else {
                "NOT powered"
            },
            if v & 2 != 0 { "enabled" } else { "disabled" },
            pls,
            if v & (1 << 3) != 0 {
                ", over-current"
            } else {
                ""
            },
            if v & (1 << 17) != 0 {
                ", connect change"
            } else {
                ""
            },
            v
        )
    }
}

/// A root port's protocol for the log: `USB 2.0`.
struct Proto<'a>(Option<&'a Protocol>);

impl fmt::Display for Proto<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(p) => write!(f, "USB {}.{:x}", p.major, p.minor >> 4),
            None => f.write_str("protocol unknown"),
        }
    }
}

/// Logs every root port's PORTSC; whether a USB 2.0 port sees a device.
fn log_ports(xhci: &MmioRegion, caps: &Caps, op: usize, ms: u64) -> bool {
    let mut seen = false;
    for port in 1..=caps.ports() {
        let v = xhci.read32(op + 0x400 + 0x10 * (port as usize - 1));
        let st = PortStatus(v);
        let proto = caps.protocol_of(port);
        if proto.is_some_and(|p| p.major <= 2) && st.connected() {
            seen = true;
        }
        info!(
            "dwc3: {} ms after the hub's reset: root port {} ({}): {}",
            ms,
            port,
            Proto(proto),
            st
        );
    }
    seen
}

/// The `dwc3-ports` thread: PORTSC a moment after the hub's reset was released, and once more
/// later if no USB 2.0 root port sees a device yet. Reads only.
fn watch_ports(xhci: MmioRegion, caps: Caps, op: usize, released: Instant) {
    sched::sleep_until(released + Duration::from_millis(PORTS_FIRST_MS));
    if log_ports(&xhci, &caps, op, PORTS_FIRST_MS) {
        info!("dwc3: a USB 2.0 root port sees a device: PHY, glue and hub are alive");
        return;
    }
    sched::sleep_until(released + Duration::from_millis(PORTS_AGAIN_MS));
    if log_ports(&xhci, &caps, op, PORTS_AGAIN_MS) {
        info!("dwc3: a USB 2.0 root port sees a device: PHY, glue and hub are alive");
        return;
    }
    let unpowered = (1..=caps.ports())
        .any(|p| !PortStatus(xhci.read32(op + 0x400 + 0x10 * (p as usize - 1))).powered());
    if caps.ppc() && unpowered {
        info!(
            "dwc3: no USB 2.0 root port sees a device, but ports are unpowered (PPC = 1): the xHCI driver must set PORTSC.PP before connects can show"
        );
    } else {
        warn!(
            "dwc3: no USB 2.0 root port sees a device {} ms after the hub's reset (ports powered): check the U2P/USB_R0 routing, the PHY values and the hub's GPIOs above",
            PORTS_AGAIN_MS
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The result, for the xHCI driver.

/// xHCI quirks Linux applies to a DWC3 (`host.c` -> `xhci-plat.c`, fact sheet section 4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // for the xHCI driver
pub struct Quirks {
    /// `XHCI_WRITE_64_HI_LO`: write ERSTBA high dword first, then low.
    pub erstba_hi_lo: bool,
    /// `XHCI_BROKEN_PORT_PED` (revisions up to 3.00a): never disable a port through PORTSC.PED.
    pub broken_port_ped: bool,
    /// `XHCI_SG_TRB_CACHE_SIZE_QUIRK`: a TD's data within a window of the TRB cache must add
    /// up to a max packet (single-buffer TDs are not affected).
    pub sg_trb_cache: bool,
}

/// A DWC3 in host mode whose xHCI registers are live (the controller not started).
#[allow(dead_code)] // for the xHCI driver
pub struct Host {
    /// The xHCI registers (capability registers at offset 0), [`XHCI_LEN`] bytes.
    pub xhci: MmioRegion,
    /// Their physical address.
    pub phys: u64,
    /// The controller's interrupt (interrupter 0), decoded from the node, not registered.
    pub irq: IrqSpec,
    /// Bus address of physical address 0 (DMA addresses = physical + this; 0 on the M5).
    pub dma_delta: u64,
    /// `dma-coherent` on the node (absent on the M5: rings and buffers need non-cacheable
    /// memory or cache maintenance).
    pub dma_coherent: bool,
    pub quirks: Quirks,
    /// GSNPSID.
    pub snpsid: u32,
    globals: MmioRegion,
    usb2_ports: u32,
    usb3_ports: u32,
    dis_u2_susphy: bool,
}

#[allow(dead_code)] // for the xHCI driver
impl Host {
    /// Linux's `dwc3_enable_susphy(true)` after the xHCI was started (fact sheet section 4.2
    /// step 14): USB3 PHY suspend allowed, USB2 PHY suspend only without
    /// `snps,dis_u2_susphy_quirk` (on the M5 it stays off).
    pub fn xhci_started(&self) {
        for n in 0..self.usb3_ports as usize {
            let off = GUSB3PIPECTL as usize + 4 * n;
            let v = self.globals.read32(off);
            self.globals.write32(off, v | GUSB3PIPECTL_SUSPHY);
        }
        if !self.dis_u2_susphy {
            for n in 0..self.usb2_ports as usize {
                let off = GUSB2PHYCFG as usize + 4 * n;
                let v = self.globals.read32(off);
                self.globals.write32(off, v | GUSB2PHYCFG_SUSPHY);
            }
        }
    }
}

static HOST: Once<Host> = Once::new();

/// The host controller the `dwc3` stage brought up, if any.
#[allow(dead_code)] // for the xHCI driver
pub fn host() -> Option<&'static Host> {
    HOST.get()
}

/// The late-init stage `dwc3`: silent unless the tree has an available host-mode DWC3.
pub fn init() {
    let fdt = dtb::get();
    let Some(node) = find(fdt) else {
        return;
    };
    match bring_up(fdt, &node) {
        Ok(h) => {
            info!(
                "dwc3: ready: xHCI registers at {:#x} ({} KiB), interrupt {} ({:?}, not enabled), DMA {}",
                h.phys,
                XHCI_LEN / 1024,
                h.irq.intid,
                h.irq.trigger,
                if h.dma_coherent {
                    "coherent"
                } else {
                    "not coherent"
                }
            );
            let _ = HOST.set(h);
        }
        Err(f) => warn!(
            "dwc3: USB bring-up stopped at '{}': {}; the system carries on without USB",
            f.step, f.why
        ),
    }
}

fn bring_up(fdt: &'static dtb::Fdt, node: &Node<'static>) -> Result<Host, Fail> {
    let (pa, len) = fdt
        .translate_reg(node)
        .next()
        .ok_or_else(|| Fail::new("dwc3 node", "no translatable reg"))?;
    if len < MIN_LEN {
        return Err(Fail::new(
            "dwc3 node",
            format!("reg too small ({:#x})", len),
        ));
    }
    let irq = dtb::irq_spec(fdt, node, 0)
        .ok_or_else(|| Fail::new("dwc3 node", "no decodable interrupt"))?;
    let dma_delta = dtb::dma_address(fdt, node, 0)
        .ok_or_else(|| Fail::new("dwc3 node", "no DMA address translation"))?;
    let cfg = config(node)?;
    let glue = fdt
        .parent_of(node)
        .filter(|p| p.is_compatible(meson_usb::COMPATIBLE));
    info!(
        "dwc3: host controller {} at {:#x}, interrupt {} ({:?}); {}",
        node.name(),
        pa,
        irq.intid,
        irq.trigger,
        match glue {
            Some(_) => "behind the Amlogic G12A/SM1 glue",
            None => "no platform glue known",
        }
    );
    let mut io = Windows::new();
    let regs = io.map(pa, len)?;
    let released = match glue {
        Some(g) => {
            let layout = meson_usb::parse(fdt, &g)?;
            for (wpa, wlen) in layout.windows() {
                io.map(wpa, wlen)?;
            }
            meson_usb::bring_up(&mut io, &layout)?
        }
        None => Instant::now(),
    };

    let core = core_init(&mut io, pa, &cfg)?;
    let rd = |io: &mut Windows, off: u64| io.read(pa + off);
    let hw = core.hw;
    info!(
        "dwc3: core GSNPSID {:#010x} (DWC_usb3 {}), {}, GHWPARAMS0..7 {:#010x} {:#010x} {:#010x} {:#010x} {:#010x} {:#010x} {:#010x} {:#010x}",
        core.snpsid,
        Rev(core.revision()),
        mode_name(hw[0]),
        hw[0],
        hw[1],
        hw[2],
        hw[3],
        hw[4],
        hw[5],
        hw[6],
        hw[7]
    );
    let (gctl, gsts, gfladj, guctl1) = (
        rd(&mut io, GCTL),
        rd(&mut io, GSTS),
        rd(&mut io, GFLADJ),
        rd(&mut io, GUCTL1),
    );
    info!(
        "dwc3: {} USB2 / {} USB3 PHY ports configured; soft reset {}; GCTL {:#010x} -> {:#010x} (port capability {}), GSTS {:#010x} (current mode {}), GFLADJ {:#010x}, GUCTL1 {:#010x}",
        core.usb2_ports,
        core.usb3_ports,
        if core.soft_reset {
            "done"
        } else {
            "skipped (host-only core)"
        },
        core.gctl_before,
        gctl,
        match (gctl >> 12) & 3 {
            1 => "host",
            2 => "DEVICE",
            3 => "OTG",
            _ => "none",
        },
        gsts,
        match gsts & 3 {
            0 => "device",
            1 => "host",
            _ => "other",
        },
        gfladj,
        guctl1
    );
    // The xHCI, read-only.
    let caps = read_caps(&mut io, pa);
    check(&io, "xhci capabilities")?;
    // A dual-role core gets GUSB2PHYCFG0 only (as in Linux); show the others it may have.
    let shown = core.usb2_ports.max(caps.usb2_ports()).min(MAX_PORTS);
    for n in 0..shown as u64 {
        let v = rd(&mut io, GUSB2PHYCFG + 4 * n);
        info!(
            "dwc3: GUSB2PHYCFG{} {:#010x} (suspend {}, UTMI {} bit, turnaround {}){}",
            n,
            v,
            if v & GUSB2PHYCFG_SUSPHY != 0 {
                "ALLOWED"
            } else {
                "off"
            },
            if v & (1 << 3) != 0 { 16 } else { 8 },
            (v >> 10) & 0xF,
            if n >= core.usb2_ports as u64 {
                " - not configured (dual-role core: Linux sets port 0 only)"
            } else {
                ""
            }
        );
    }
    info!(
        "dwc3: xHCI {:x}.{:02x}: capability length {:#x}, {} slots, {} ports, {} interrupters, {} scratchpad buffers, 64-bit addressing {}, {}-byte contexts, port power control {}, doorbells at {:#x}, runtime at {:#x}{}",
        caps.version >> 8,
        caps.version & 0xFF,
        caps.caplength,
        caps.slots(),
        caps.ports(),
        caps.interrupters(),
        caps.scratchpads(),
        if caps.ac64() { "yes" } else { "no" },
        if caps.csz() { 64 } else { 32 },
        if caps.ppc() { "yes" } else { "no" },
        caps.dboff,
        caps.rtsoff,
        if caps.legacy {
            ", legacy-support capability present"
        } else {
            ""
        }
    );
    for p in caps.protocols() {
        info!(
            "dwc3: xHCI protocol USB {}.{:x}: root ports {}..{}",
            p.major,
            p.minor >> 4,
            p.first,
            (p.first as u32 + p.count as u32).saturating_sub(1)
        );
    }
    if !caps.ext_ok {
        info!("dwc3: xHCI extended capability list cut short (not walked further)");
    }
    let Some(op) = caps.op_base() else {
        return Err(Fail::new(
            "xhci capabilities",
            format!(
                "capability length {:#x} with {} ports does not fit the window",
                caps.caplength,
                caps.ports()
            ),
        ));
    };
    let (usbcmd, usbsts) = (rd(&mut io, op as u64), rd(&mut io, op as u64 + 4));
    info!(
        "dwc3: xHCI USBCMD {:#010x} ({}), USBSTS {:#010x} ({}{}) - not started here",
        usbcmd,
        if usbcmd & 1 != 0 {
            "RUNNING"
        } else {
            "stopped"
        },
        usbsts,
        if usbsts & 1 != 0 {
            "halted"
        } else {
            "NOT halted"
        },
        if usbsts & (1 << 11) != 0 {
            ", controller not ready"
        } else {
            ""
        }
    );
    check(&io, "xhci registers")?;

    let xhci = regs.subregion(0, XHCI_LEN);
    let spawned = sched::spawn("dwc3-ports", move || watch_ports(xhci, caps, op, released));
    if spawned.is_err() {
        info!("dwc3: cannot start the port watcher (no PORTSC report)");
    }
    let rev = core.revision();
    Ok(Host {
        xhci,
        phys: pa,
        irq,
        dma_delta,
        dma_coherent: cfg.dma_coherent,
        quirks: Quirks {
            erstba_hi_lo: true,
            broken_port_ped: rev <= REV_300A,
            sg_trb_cache: true,
        },
        snpsid: core.snpsid,
        globals: regs,
        usb2_ports: core.usb2_ports,
        usb3_ports: core.usb3_ports,
        dis_u2_susphy: cfg.dis_u2_susphy,
    })
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::vec::Vec;

    use super::*;
    use crate::drivers::meson_usb::testing::{Op, Recorder, m5_tree};

    const B: u64 = 0xFF50_0000;

    fn m5_config() -> Config {
        let blob = m5_tree(|_| {});
        let f = Fdt::new(&blob).unwrap();
        config(&find(&f).unwrap()).unwrap()
    }

    crate::ktest!(
        fn dwc3_node_found_only_in_host_mode() {
            let blob = m5_tree(|_| {});
            let f = Fdt::new(&blob).unwrap();
            let n = find(&f).unwrap();
            assert_eq!(n.name(), "usb@ff500000");
            assert_eq!(
                config(&n).unwrap(),
                Config {
                    fladj: Some(0x20),
                    parkmode_disable_ss: true,
                    dis_u2_susphy: true,
                    dma_coherent: false
                }
            );
            // OTG, a disabled glue, a frame length that does not fit: not used / refused.
            let blob = m5_tree(|t| {
                t.node_mut("/soc/usb@ffe09000/usb@ff500000")
                    .unwrap()
                    .set_str("dr_mode", "otg");
            });
            assert!(find(&Fdt::new(&blob).unwrap()).is_none());
            let blob = m5_tree(|t| {
                t.node_mut("/soc/usb@ffe09000")
                    .unwrap()
                    .set_str("status", "disabled");
            });
            assert!(find(&Fdt::new(&blob).unwrap()).is_none());
            let blob = m5_tree(|t| {
                t.node_mut("/soc/usb@ffe09000/usb@ff500000")
                    .unwrap()
                    .set_u32("snps,quirk-frame-length-adjustment", 0x40);
            });
            let f = Fdt::new(&blob).unwrap();
            assert!(config(&find(&f).unwrap()).is_err());
            // The interrupt decodes to INTID 62, level (SPI 30).
            let blob = m5_tree(|_| {});
            let f = Fdt::new(&blob).unwrap();
            let n = find(&f).unwrap();
            let raw = f.interrupt_specs(&n).next().unwrap();
            assert_eq!(raw.cells(), &[0, 30, 4]);
            assert!(raw.parent.unwrap().is_compatible("arm,gic-400"));
        }
    );

    /// A dual-role 3.00a core as U-Boot might leave it.
    fn drd_core() -> Recorder {
        let mut io = Recorder::new(&[
            (B + GSNPSID, 0x5533_300A),
            (B + GHWPARAMS0, 0x2020_400A),
            (B + GHWPARAMS0 + 4, 0x0100_0000),
            (B + GUSB3PIPECTL, 0x0802_0002),
            (B + GUSB2PHYCFG, 0x0000_2440),
            (B + DCTL, 0x8000_0000),
            (B + GCTL, 0x0020_2039),
            (B + GFLADJ, 0x0C00_0000),
        ]);
        io.self_clearing.push((B + DCTL, DCTL_CSFTRST));
        io
    }

    crate::ktest!(
        fn dwc3_core_init_writes_the_fact_sheet_sequence() {
            let mut io = drd_core();
            let core = core_init(&mut io, B, &m5_config()).unwrap();
            assert_eq!(
                (core.usb2_ports, core.usb3_ports, core.soft_reset),
                (1, 1, true)
            );
            assert_eq!(
                io.ops,
                [
                    // GUSB3PIPECTL0: UX_EXIT_PX and SUSPHY cleared.
                    Op::W(0xFF50_C2C0, 0x0000_0002),
                    // GUSB2PHYCFG0: SUSPHY cleared, ENBLSLPM set, PHYIF/USBTRDTIM kept.
                    Op::W(0xFF50_C200, 0x0000_2500),
                    // DCTL: CSFTRST set, RUN_STOP cleared; completes at once here.
                    Op::W(0xFF50_C704, 0x4000_0000),
                    // GCTL: SCALEDOWN, DISSCRAMBLE and (clock gating, 3.00a) DSBLCLKGTNG clear.
                    Op::W(0xFF50_C110, 0x0020_2000),
                    // GFLADJ: 0x20 with SDBND_SEL.
                    Op::W(0xFF50_C630, 0x0C00_00A0),
                    // GUCTL1: PARKMODE_DISABLE_SS.
                    Op::W(0xFF50_C11C, 0x0002_0000),
                    // GCTL: port capability host.
                    Op::W(0xFF50_C110, 0x0020_1000),
                ]
            );
            // A GFLADJ already at 0x20 is left alone.
            let mut seeded = Recorder::new(&[
                (B + GSNPSID, 0x5533_300A),
                (B + GHWPARAMS0, 0x2),
                (B + GFLADJ, 0x8000_0020),
            ]);
            seeded.self_clearing.push((B + DCTL, DCTL_CSFTRST));
            core_init(&mut seeded, B, &m5_config()).unwrap();
            assert!(
                !seeded
                    .ops
                    .iter()
                    .any(|o| matches!(o, Op::W(a, _) if *a == B + GFLADJ))
            );
            // A 2.40a core gets neither GFLADJ nor GUCTL1, and with clock gating keeps the
            // clock gating disabled (2.10a..2.50a).
            let mut io2 = Recorder::new(&[
                (B + GSNPSID, 0x5533_240A),
                (B + GHWPARAMS0, 0x2),
                (B + GHWPARAMS0 + 4, 0x0100_0000),
                (B + GFLADJ, 0x20),
            ]);
            io2.self_clearing.push((B + DCTL, DCTL_CSFTRST));
            core_init(&mut io2, B, &m5_config()).unwrap();
            let gctl: Vec<Op> = io2
                .ops
                .iter()
                .copied()
                .filter(|o| matches!(o, Op::W(a, _) if *a == B + GCTL))
                .collect();
            assert_eq!(gctl, [Op::W(B + GCTL, 0x401), Op::W(B + GCTL, 0x1401)]);
            assert!(
                !io2.ops
                    .iter()
                    .any(|o| matches!(o, Op::W(a, _) if *a == B + GFLADJ || *a == B + GUCTL1))
            );
        }
    );

    crate::ktest!(
        fn dwc3_core_init_failures() {
            // Not a DWC_usb3: nothing written.
            let mut io = Recorder::new(&[(B + GSNPSID, 0xFFFF_FFFF)]);
            let e = core_init(&mut io, B, &m5_config()).unwrap_err();
            assert_eq!(e.step, "dwc3 identify");
            assert!(io.ops.is_empty());
            // A soft reset that never completes: bounded wait, then the step fails.
            let mut io = drd_core();
            io.self_clearing.clear();
            let e = core_init(&mut io, B, &m5_config()).unwrap_err();
            assert_eq!(e.step, "dwc3 soft reset");
            let waits = io
                .ops
                .iter()
                .filter(|o| **o == Op::D(RESET_STEP_US))
                .count();
            assert_eq!(waits as u32, RESET_TRIES);
        }
    );

    /// An xHCI 1.10 with 2 USB 2.0 ports (1-2) and 1 USB 3.0 port (3).
    fn xhci_regs() -> Vec<(u64, u32)> {
        alloc::vec![
            (B, 0x0110_0020),
            (B + 0x4, 0x0300_0140),
            (B + 0x8, 0x0420_00F1),
            (B + 0x10, 0x0200_0005),
            (B + 0x14, 0x480),
            (B + 0x18, 0x440),
            (B + 0x800, 0x0000_0401),
            (B + 0x810, 0x0200_0402),
            (B + 0x818, 0x0000_0201),
            (B + 0x820, 0x0300_0002),
            (B + 0x828, 0x0000_0103),
        ]
    }

    crate::ktest!(
        fn dwc3_xhci_caps_decoded() {
            let mut io = Recorder::new(&xhci_regs());
            let c = read_caps(&mut io, B);
            assert!(io.ops.is_empty(), "reading capabilities writes nothing");
            assert_eq!((c.caplength, c.version), (0x20, 0x0110));
            assert_eq!((c.slots(), c.interrupters(), c.ports()), (64, 1, 3));
            assert_eq!((c.ac64(), c.csz(), c.ppc()), (true, true, false));
            assert_eq!(c.scratchpads(), (1 << 5) | 0);
            assert!(c.legacy && c.ext_ok);
            assert_eq!((c.usb2_ports(), c.usb3_ports()), (2, 1));
            assert_eq!(c.protocol_of(2).unwrap().major, 2);
            assert_eq!(c.protocol_of(3).unwrap().major, 3);
            assert!(c.protocol_of(4).is_none());
            assert_eq!(c.op_base(), Some(0x20));
            // A list running out of the window is cut short there.
            let mut regs = xhci_regs();
            regs.retain(|&(a, _)| a != B + 0x10);
            regs.push((B + 0x10, 0x1FFF_0005));
            let mut io = Recorder::new(&regs);
            let c = read_caps(&mut io, B);
            assert!(!c.ext_ok && c.protocols().is_empty());
            // A dead bus (all ones): no operational registers to trust.
            let mut io = Recorder::new(&[(B, 0xFFFF_FFFF), (B + 0x4, 0xFFFF_FFFF)]);
            assert_eq!(read_caps(&mut io, B).op_base(), None);
        }
    );

    crate::ktest!(
        fn dwc3_host_only_core_counts_ports_from_the_xhci() {
            let mut regs = xhci_regs();
            regs.extend_from_slice(&[
                (B + GSNPSID, 0x5533_330A),
                (B + GHWPARAMS0, 0x2020_4009),
                (B + GUSB2PHYCFG + 4, 0x40),
            ]);
            let mut io = Recorder::new(&regs);
            let core = core_init(&mut io, B, &m5_config()).unwrap();
            assert_eq!(
                (core.usb2_ports, core.usb3_ports, core.soft_reset),
                (2, 1, false)
            );
            assert_eq!(mode_name(core.hw[0]), "host-only");
            assert!(io.ops.contains(&Op::W(B + GUSB2PHYCFG + 4, 0x100)));
            assert!(io.ops.contains(&Op::W(B + GUSB3PIPECTL, 0)));
            assert!(
                !io.ops
                    .iter()
                    .any(|o| matches!(o, Op::W(a, _) if *a == B + DCTL))
            );
        }
    );

    crate::ktest!(
        fn dwc3_portsc_and_revision_text() {
            let s = alloc::format!("{}", PortStatus(0x0000_0E03 | (1 << 17)));
            assert!(
                s.starts_with("CONNECTED, high speed, powered, enabled, link U0, connect change"),
                "{}",
                s
            );
            let s = alloc::format!("{}", PortStatus(0x0000_02A0));
            assert!(
                s.starts_with("nothing connected, powered, disabled, link RxDetect"),
                "{}",
                s
            );
            let s = alloc::format!("{}", PortStatus(0));
            assert!(s.contains("NOT powered"), "{}", s);
            assert_eq!(alloc::format!("{}", Rev(0x300A)), "3.00a");
            assert_eq!(alloc::format!("{}", Rev(0x290B)), "2.90b");
        }
    );
}
