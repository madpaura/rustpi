//! Device drivers and the kernel-internal device APIs built on them.
//!
//! * [`display`] — the primary display ([`display::DisplayDevice`]: mode, framebuffer pages,
//!   `present(rects)`, hardware cursor). Backed by virtio-gpu, else a linear framebuffer
//!   ([`lfb`]: firmware `simple-framebuffer`, QEMU `ramfb` through [`fw_cfg`]).
//! * [`input`] — unified, timestamped evdev-style event stream ([`input::InputQueue`]).
//!   Backed by virtio-input (keyboard, tablet, mouse).
//! * [`block`] — [`block::BlockDevice`] trait + registry. Backed by virtio-blk, and by
//!   [`partition`] for vibeOS GPT partitions (the data volume of a UEFI boot disk).
//! * [`entropy`] — random bytes from the host (virtio-rng), when present.
//! * [`bcm2835_mbox`] / [`bcm2835_fb`] — Raspberry Pi VideoCore mailbox and the framebuffer it
//!   allocates.
//! * [`bcm2835_rng`] / [`bcm2835_wdt`] — Raspberry Pi hardware RNG (entropy) and PM watchdog (reset /
//!   power off without PSCI).
//! * [`meson_rng`] / [`meson_clk`] — Banana Pi BPI-M5 (Amlogic S905X3) hardware RNG (entropy) and
//!   the peripheral clock gates its drivers switch on.
//! * [`meson_vpu`] — the BPI-M5's display: U-Boot's picture taken over with vertical-sync page
//!   flips (the pure half is `vibe-vpu`).
//! * [`meson_vdec`] — the BPI-M5's H.264 hardware decoder (the pure half is `vibe-vdec`), with
//!   [`meson_canvas`], the one owner of the SoC's canvas table, and `mm::media`'s pool.
//! * [`meson_wdt`] — the BPI-M5's SoC watchdog, armed and serviced by `crate::stall` with `wdt=`.
//! * [`dwc3`] — the BPI-M5's USB host up to live xHCI registers ([`dwc3::host`]): the DWC3 core
//!   in host mode, and in front of it the Amlogic glue and USB2 PHYs ([`meson_usb`]), the power
//!   domain ([`meson_pwrc`]), resets ([`meson_reset`]) and the hub's GPIOs ([`meson_gpio`]).
//! * [`mmc`] — SD cards and eMMC as block devices (the protocol is `vibe-mmc`): the Pi's
//!   [`sdhost`] and the BPI-M5's [`meson_mmc`] (SD slot, eMMC) behind it.
//! * [`dwmac`] — the BPI-M5's wired Ethernet (DesignWare GMAC + Amlogic glue + RTL8211F), a
//!   [`net::NetDevice`] on the pure `vibe-gmac`.
//! * [`genet`] — the Raspberry Pi 4's wired Ethernet (Broadcom GENET v5 + BCM54213PE).
//! * [`hevc_dec`] — the Raspberry Pi 4's H.265 decoder block (`HEVC_OPEN`, `HEVC_DECODE`).
//! * [`rtc`] — wall-clock time from the PL031 real-time clock, when present.
//! * [`pci`] — PCI host bridges (ECAM), enumeration, BAR assignment, INTx and MSI-X.
//! * [`virtio`] — the virtio-mmio and virtio-pci transports, split virtqueues and the
//!   per-device drivers.
//!
//! Everything here is brought up by the `pci` late-init stage ([`pci::init`]: scan and resource
//! assignment, no drivers), then the `virtio` stage ([`virtio::init`]: devices on both buses),
//! then the `display` stage ([`display::init`]) picks a framebuffer fallback if virtio-gpu is
//! absent.

pub mod bcm2835_clk;
pub mod bcm2835_dma;
pub mod bcm2835_fb;
pub mod bcm2835_gpio;
pub mod bcm2835_i2c;
pub mod bcm2835_pwm;
pub mod bcm2711_pl011;
pub mod bcm2835_spi;
pub mod spi_lcd;
pub mod bcm2835_uart1;
pub mod bcm2835_hvs;
pub mod bcm2835_mbox;
pub mod bcm2835_rng;
pub mod bcm2711_emmc2;
pub mod bcm2711_rng200;
pub mod bcm2835_wdt;
pub mod block;
pub mod display;
pub mod dwc3;
pub mod dwmac;
pub mod genet;
pub mod hevc_dec;
pub mod edid;
pub mod entropy;
pub mod fw_cfg;
#[cfg(feature = "selftest")]
mod gfxdemo;
pub mod input;
pub mod leds;
pub mod lfb;
pub mod mmc;
pub mod meson_canvas;
pub mod meson_clk;
pub mod meson_dmc;
pub mod meson_gpio;
pub mod meson_mmc;
pub mod meson_pwrc;
pub mod meson_reset;
pub mod meson_rng;
pub mod meson_usb;
pub mod meson_vdec;
pub mod meson_vpu;
pub mod meson_wdt;
pub mod net;
pub mod observer;
pub mod partition;
pub mod pci;
pub mod rtc;
pub mod sdhci;
pub mod sdhost;
pub mod serial;
pub mod usb;
pub mod vchiq;
pub mod vcsm;
pub mod virtio;
pub mod wifi;
pub mod bt;
