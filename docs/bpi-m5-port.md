# Banana Pi BPI-M5 port: hardware and boot facts

Fact sheet for porting the kernel to the Banana Pi BPI-M5 (Amlogic S905X3, SoC family "SM1",
4x Cortex-A55, 4 GiB LPDDR4, 16 GB eMMC). Compiled 2026-12-10 from Linux mainline and U-Boot
mainline sources, Armbian's build tree and Banana Pi's docs (see `## Sources`). No QEMU model
exists. Items marked **(unverified)** were not confirmed in a primary source; the full list is in
`## Not verified`.

Conventions: "SPI n" = GIC shared peripheral interrupt n = GIC INTID n+32. "PPI n" = INTID n+16.
Trigger names are the DT flags (the GIC-400 itself only distinguishes level/edge for SPIs).
Addresses are CPU physical; all buses use `ranges` that translate 1:1 into the parent
(`/soc` has empty `ranges`; child buses add their base, which has been added in the tables).

Device-tree include chain (Linux mainline): `meson-sm1-bananapi-m5.dts` includes
`meson-sm1-bananapi.dtsi` (board, shared with BPI-M2 Pro), which includes `meson-sm1.dtsi`, which
includes `meson-g12-common.dtsi`. U-Boot builds the same upstream DTS (`CONFIG_OF_UPSTREAM`,
implied by `MESON_G12A`) plus `meson-sm1-bananapi-m5-u-boot.dtsi`, `meson-sm1-u-boot.dtsi` and
`meson-g12-common-u-boot.dtsi`; differences matter when the kernel is handed U-Boot's own tree
(see section 10).

## 1. Core platform

### Root, CPUs, memory

| Item | Value |
|---|---|
| `/model` | `"Banana Pi BPI-M5"` |
| `/compatible` | `"bananapi,bpi-m5", "amlogic,sm1"` |
| `/` `#address-cells` / `#size-cells` | 2 / 2; `interrupt-parent = <&gic>` |
| `/cpus` | `#address-cells = 2`, `#size-cells = 0` |
| `cpu@0..cpu@3` | `compatible = "arm,cortex-a55"`, `reg = <0x0 0x0>`, `<0x0 0x1>`, `<0x0 0x2>`, `<0x0 0x3>`, `enable-method = "psci"`, L1 I/D 32 KiB, 32-byte lines, `next-level-cache = <&l2>` (256 KiB, 64-byte lines), `cpu-supply = <&vddcpu>` (PWM regulator, 690..1050 mV) |
| `/memory@0` (board dtsi) | `reg = <0x0 0x0 0x0 0x40000000>` (1 GiB placeholder). U-Boot rewrites it (section 9). Real board: 4 GiB, of which the lower 0xF500_0000 is usable RAM (section 9) |
| `/memreserve/` | none in the source tree; U-Boot adds some at boot (section 9) |
| xtal | `/xtal-clk`: `fixed-clock`, 24 000 000 Hz |

**MPIDR vs `reg`.** A Banana Pi BPI-M5 boot log (kernel 5.8.7-meson64, Banana Pi DT
"Banana Pi BPI-M5 (20200920A2)") prints `CPU1: Booted secondary processor 0x0000000100`,
`0x...0200`, `0x...0300` and `CPU: All CPU(s) started at EL2`. Linux prints
`MPIDR_EL1 & 0xff00ffffff` there, so the hardware affinity is **Aff1 = core number, Aff0 = 0**
(the Cortex-A55/DynamIQ layout), i.e. 0x000, 0x100, 0x200, 0x300. The mainline DT `reg` values
are 0, 1, 2, 3. They do **not** match the hardware MPIDR. Mainline Linux passes the DT `reg`
value as the PSCI `CPU_ON` target; whether Amlogic's BL31 accepts 1/2/3, 0x100/0x200/0x300 or
both is **(unverified)**. The kernel must not derive "CPU index" from MPIDR==reg.

### `/reserved-memory` (from `meson-g12-common.dtsi`; `#address-cells/#size-cells = 2`, `ranges`)

| Node | Address | Size | `no-map` | Purpose |
|---|---|---|---|---|
| `secmon@5000000` (`secmon_reserved`) | 0x0500_0000 | 0x0030_0000 (3 MiB) | yes | BL31 (ARM Trusted Firmware) |
| `secmon@5300000` (`secmon_reserved_bl32`) | 0x0530_0000 | 0x0200_0000 (32 MiB) | yes | BL32 |
| `linux,cma` | dynamic (no `reg`) | `size = 0x1000_0000` (256 MiB), `alignment = 0x40_0000` | no (`reusable`, `linux,cma-default`) | Linux CMA pool; a non-Linux kernel can ignore it |

So the firmware hole is 0x0500_0000..0x072F_FFFF. RAM starts at physical 0 and 0..0x04FF_FFFF is
ordinary RAM (U-Boot itself runs at 0x0100_0000, `CONFIG_TEXT_BASE`).

### PSCI, timer, GIC

| Node | Facts |
|---|---|
| `/psci` | `compatible = "arm,psci-1.0"`, `method = "smc"`. Boot log: `PSCIv1.0 detected in firmware`, `MIGRATE_INFO_TYPE not supported`, `SMC Calling Convention v1.1` |
| `/timer` | `compatible = "arm,armv8-timer"`, interrupts (in binding order secure-phys, NS-phys, virt, hyp): PPI 13 (INTID 29), PPI 14 (INTID 30), PPI 11 (INTID 27), PPI 10 (INTID 26), all `IRQ_TYPE_LEVEL_LOW`, CPU mask 0xff; `arm,no-tick-in-suspend`. No `clock-frequency`: read `CNTFRQ_EL0` (expected 24 MHz, **unverified**) |
| `/soc/interrupt-controller@ffc01000` (`gic`) | `compatible = "arm,gic-400"`, `#interrupt-cells = 3`. `reg`: GICD 0xFFC0_1000 (0x1000), GICC 0xFFC0_2000 (0x2000), GICH 0xFFC0_4000 (0x2000), GICV 0xFFC0_6000 (0x2000). Maintenance interrupt PPI 9 (INTID 25), level-high. U-Boot's `meson64.h` uses the same GICD/GICC bases |

GIC-400 from the non-secure side: Linux on this board logs `GIC: Using split EOI/Deactivate mode`,
which it only does when entered at EL2 with an 8 KiB GICC region; the existing RustPi GICv2
driver's assumptions (NS GICD/GICC access, EOImode) should hold. Interrupt group configuration is
done by BL31 **(unverified details)**. Highest SPI used in the DT is 223 (PCIe legacy INTx), so
expect at least 256 INTIDs; read `GICD_TYPER`. The HHI gate `gic` (HHI_GCLK_MPEG2 bit 30) exists
in Linux's clock driver; leave it alone.

## 2. Debug console (`uart_AO`)

### Node

| Property | Value |
|---|---|
| Path / label | `/soc/bus@ff800000/serial@3000` (`uart_AO`) |
| `compatible` | `"amlogic,meson-g12a-uart", "amlogic,meson-gx-uart", "amlogic,meson-ao-uart"` |
| `reg` | 0xFF80_3000, size 0x18 |
| `interrupts` | SPI 193 (INTID 225), `IRQ_TYPE_EDGE_RISING` |
| `clocks` / `clock-names` | `<&xtal>` "xtal", `<&clkc_AO CLKID_AO_UART>` "pclk", `<&xtal>` "baud" (24 MHz) |
| status on M5 | `okay` (board dtsi), `pinctrl-0 = <&uart_ao_a_pins>` = GPIOAO_0 (TX), GPIOAO_1 (RX), pull-up |
| `/aliases` | `serial0 = &uart_AO`, `ethernet0 = &ethmac`; from common dtsi `mmc0 = &sd_emmc_b` (SD), `mmc1 = &sd_emmc_c` (eMMC), `mmc2 = &sd_emmc_a` |
| `/chosen/stdout-path` | `"serial0:115200n8"` |
| Linux earlycon | matches compatible `"amlogic,meson-ao-uart"` |

Other UARTs (all `status = "disabled"`): `uart_AO_B` 0xFF80_4000 SPI 197; `uart_A` 0xFFD2_4000
SPI 26 (`fifo-size = <128>`, reaches 40-pin header pins 8/10, RTS/CTS on 31/29); `uart_B`
0xFFD2_3000 SPI 75; `uart_C` 0xFFD2_2000 SPI 93. All edge-rising, same compatible minus
`meson-ao-uart` for the EE ones.

### Physical connection

`CON2`, a 3-pin debug header: pin 1 GND, pin 2 UART0-RX, pin 3 UART0-TX (Banana Pi docs; the board
DT names GPIOAO_0 "DEBUG TX", GPIOAO_1 "DEBUG RX"). Level: 3.3 V **(unverified; the AO pad
domain is fed from `VDDAO_3V3` in the DT, the schematic was not read)**. 115200 8N1.

### Register map (from `meson_uart.c`; 32-bit registers)

| Offset | Name | Use |
|---|---|---|
| 0x00 | WFIFO | write a byte (bits 7:0) to the TX FIFO |
| 0x04 | RFIFO | read a byte (bits 7:0) from the RX FIFO |
| 0x08 | CONTROL | see below |
| 0x0C | STATUS | see below |
| 0x10 | MISC | IRQ thresholds |
| 0x14 | REG5 | baud rate generator |

CONTROL bits: 12 TX_EN; 13 RX_EN; 15 TWO_WIRE_EN (1 = no RTS/CTS; Linux sets it unless hardware
flow control); 17:16 stop bits (0 = 1, 1 = 2); 18 parity odd; 19 parity enable; 21:20 data
length (0 = 8, 1 = 7, 2 = 6, 3 = 5 bits); 22 TX_RST; 23 RX_RST; 24 CLEAR_ERR; 27 RX_INT_EN;
28 TX_INT_EN. TX_RST, RX_RST and CLEAR_ERR do not self-clear: set, then clear in a second write.

STATUS bits: 16 parity error; 17 frame error; 18 TX FIFO write error (Linux counts it as overrun);
20 RX_EMPTY; 21 TX_FULL; 22 TX_EMPTY; 25 XMIT_BUSY (shifter active). "Transmitter idle" =
TX_EMPTY set and XMIT_BUSY clear. FIFO fill-level fields exist in the low bits **(unverified;
not used by Linux)**.

MISC: bits 7:0 RX threshold, bits 15:8 TX threshold. Linux writes RX threshold 1 and TX threshold
fifosize/2 (32). Exact comparison semantics (>= / <) are not stated in the driver
**(unverified)**; with these values an RX interrupt fires when at least one byte is waiting and a
TX interrupt fires when the TX FIFO has drained below half.

REG5: bits 22:0 divisor; 23 USE_NEW_BAUD; 24 USE_XTAL (crystal as source); 26 XTAL "no divide"
select (U-Boot name, default 0 = divide by 3); 27 XTAL_DIV2 (G12A and later). Baud =
source / (divisor + 1).

FIFO depth: 64 bytes for the AO UARTs (Linux default), 128 for EE `uart_A`.

Minimal driver procedure (derived from Linux `startup`, `reset`, IRQ handler):

1. Reset: CONTROL |= TX_RST | RX_RST | CLEAR_ERR, then clear those three bits.
2. Enable: CONTROL |= TX_EN | RX_EN.
3. Thresholds: MISC = (TX threshold << 8) | RX threshold.
4. Interrupts: CONTROL |= RX_INT_EN (and TX_INT_EN only while there is queued output; Linux
   clears TX_INT_EN in `stop_tx`).
5. Polling TX: wait while STATUS.TX_FULL, write WFIFO. Polling RX: if !STATUS.RX_EMPTY, read RFIFO.
6. Errors: if STATUS & (bits 16|17|18), pulse CLEAR_ERR (set then clear), then read the byte.
   A frame error with byte 0 is a break.

Interrupt acknowledge: there is no status-clear register. Linux's handler drains RFIFO until
RX_EMPTY and refills WFIFO until TX_FULL (or disables TX_INT_EN when nothing is left). The GIC
line is edge-triggered, so the handler must fully drain/refill or it may never see another edge
**(inference from the edge trigger)**.

### State left by U-Boot

U-Boot's `serial_meson` probe writes REG5 = USE_XTAL | USE_NEW_BAUD | divisor with the crystal
divided by 3: divisor = round(24 MHz / 3 / 115200) - 1 = 68, i.e. **REG5 = 0x0180_0044**, then
pulses TX_RST/RX_RST/CLEAR_ERR and sets TX_EN | RX_EN. It never sets RX_INT_EN/TX_INT_EN or
MISC. It does not touch data-length/parity/stop/TWO_WIRE bits (whatever BL2/reset left, which
works as 8N1). A kernel that never writes REG5 keeps 115200. (Linux instead programs XTAL_DIV2:
divisor round(12 MHz / 115200) - 1 = 103, REG5 = 0x0980_0067; both are within 0.5 %.)
`CONFIG_DEBUG_UART_BASE = 0xff803000`, `CONFIG_DEBUG_UART_CLOCK = 24000000` in the defconfig.

## 3. Entropy (`hwrng`)

| Property | Value |
|---|---|
| Path / label | `/soc/bus@ff600000/bus@30000/rng@218` (`hwrng`) |
| `compatible` | `"amlogic,meson-rng"` |
| `reg` | 0xFF63_0218, size 0x4 |
| `interrupts` | none |
| `clocks` | `<&clkc CLKID_RNG0>`, `clock-names = "core"` |
| status | no `status` property, i.e. enabled |

Driver semantics (`meson-rng.c`, non-S4 path): one 32-bit read of offset 0x00 returns one random
word. There is no ready/status bit, no configuration register and no documented refill rate;
Linux reads it on demand and does not set an entropy quality. Treat it as a seed source mixed into
a CSPRNG, not as a full-entropy source.

Clock gate: `CLKID_RNG0` = HHI_GCLK_MPEG0 (0xFF63_C140) bit 12 (Linux `g12a_rng0`, flag
`CLK_IGNORE_UNUSED`). U-Boot's `RNG_MESON` (default y with `DM_RNG`, which `ARCH_MESON` implies)
enables this gate in probe and uses the RNG to write `/chosen/kaslr-seed` before every boot; its
`remove` (which disables the gate) is not run by `bootm` (no DM removal flag), so the gate is
expected to be on at kernel entry **(inference)**. Setting bit 12 again is harmless.

## 4. Storage

### Nodes

| | `sd_emmc_b` (microSD) | `sd_emmc_c` (eMMC) |
|---|---|---|
| Path | `/soc/mmc@ffe05000` | `/soc/mmc@ffe07000` |
| `compatible` (Linux DT) | `"amlogic,meson-axg-mmc"` | `"amlogic,meson-axg-mmc"` |
| `compatible` (U-Boot's DT) | `"amlogic,meson-sm1-mmc"` (only) | `"amlogic,meson-sm1-mmc"` (only) |
| `reg` | 0xFFE0_5000, 0x800 | 0xFFE0_7000, 0x800 |
| `interrupts` | SPI 190 (INTID 222), level-high | SPI 191 (INTID 223), level-high |
| `clocks` | "core" `CLKID_SD_EMMC_B` (HHI_GCLK_MPEG0 bit 25), "clkin0" `CLKID_SD_EMMC_B_CLK0` (assigned 24 MHz), "clkin1" `CLKID_FCLK_DIV2` | same with `_C` (gate bit 26) |
| `resets` | `RESET_SD_EMMC_B` (id 45) | `RESET_SD_EMMC_C` (id 46) |
| status on M5 | `okay` | `okay` |
| `bus-width` | 4 | 8 |
| speed | `cap-sd-highspeed`, `max-frequency = <35000000>` (comment: boot failures at 50 MHz) | `cap-mmc-highspeed`, `mmc-ddr-1_8v`, `mmc-hs200-1_8v`, `max-frequency = <200000000>` |
| card detect | `cd-gpios = <&gpio GPIOC_6 GPIO_ACTIVE_LOW>`; `disable-wp` | `disable-wp`; `mmc-pwrseq = <&emmc_pwrseq>` (reset GPIO BOOT_12, active low) |
| `vmmc-supply` | `tflash_vdd` (3.3 V, GPIOH_8 open-drain enable, always-on) | `vddao_3v3` (fixed 3.3 V) |
| `vqmmc-supply` | `vddio_c` (GPIO regulator 1.8/3.3 V: GPIOAO_6 selects, 1 = 3.3 V; enable GPIOE_2; always-on) | `emmc_1v8` (fixed 1.8 V) |
| pins | `sdcard_c_pins` = GPIOC_0..5 (D0..D3, CLK, CMD), pull-up; "clk-gate" state `sdcard_clk_gate_c_pins` | `emmc_ctrl_pins`, `emmc_data_8b_pins`, `emmc_ds_pins`; "clk-gate" `emmc_clk_gate_pins` |

`sd_emmc_a` (0xFFE0_3000, SPI 189, SDIO for the optional Wi-Fi board) is disabled.
Banana Pi's docs: under Linux SD is `mmcblk1`, eMMC `mmcblk0` (vendor kernel); mainline aliases
make SD `mmc0`.

### Controller summary (`meson-gx-mmc.c`, enough to size a driver)

A custom Amlogic controller, not SDHCI. Registers (v3 layout, used by `axg`/`sm1`):
0x00 CLOCK (bits 5:0 divider, 7:6 source: 0 = clkin0 24 MHz xtal, 1 = clkin1 fclk_div2;
9:8 core phase, 11:10 TX phase, 13:12 RX phase, 21:16 TX delay, 27:22 RX delay, 28 always-on),
0x04/0x08 DELAY1/2, 0x0C ADJUST, 0x10 CALOUT, 0x40 START (bit 0 descriptor-init, bit 1
descriptor-busy, bits 31:2 descriptor address), 0x44 CFG (bus width 1/4/8, DDR, block length
log2, response timeout, stop-clock bit 22, auto-clock bit 23), 0x48 STATUS (bit 31 busy, data
line levels in 23:16), 0x4C IRQ_EN / IRQ status bits (RX CRC errors 7:0, TX CRC 8, descriptor
error 9, response CRC 10, response timeout 11, descriptor timeout 12, end-of-chain 13,
response-status 14, SDIO 15), 0x50 CMD_CFG, 0x54 CMD_ARG, 0x58 CMD_DAT (DMA address),
0x5C..0x68 CMD_RSP0..3. Commands are 16-byte descriptors {cmd_cfg, cmd_arg, cmd_data, cmd_resp}
that can be chained in DRAM or written straight into 0x50..0x5C (writing CMD_ARG/0x54, last, starts it;
driver-level detail in `bpi-m5-net-mmc.md`).
CMD_CFG: 8:0 length, 9 block mode, 10 R1b, 11 end-of-chain, 15:12 timeout (log2 ms), 16 no-resp,
17 no-cmd, 18 data I/O, 19 write, 20 resp-no-CRC, 21 136-bit resp, 22 resp to DDR, 23 data to
internal SRAM, 29:24 command index, 30 error, 31 owner. Internal SRAM buffer at offset 0x200
(1536 bytes). Data DMA from DRAM is native. Estimate: a polled, single-descriptor PIO/DMA SD
driver is a few hundred lines; HS200 tuning on eMMC is extra.

## 5. USB

### Nodes

| Node | Facts |
|---|---|
| `usb` (`/soc/usb@ffe09000`) | `compatible = "amlogic,meson-g12a-usb-ctrl"`, `reg` 0xFFE0_9000 size 0xA0, SPI 16 (INTID 48) level-high (ID-change IRQ), `clocks = <&clkc CLKID_USB>` (HHI_GCLK_MPEG1 bit 26), `resets = <&reset RESET_USB>` (id 34), `dr_mode = "otg"`, `phys = <&usb2_phy0>, <&usb2_phy1>, <&usb3_pcie_phy PHY_TYPE_USB3>`, `phy-names = "usb2-phy0", "usb2-phy1", "usb3-phy0"`, `power-domains = <&pwrc PWRC_SM1_USB_ID>`; **`okay`** on M5 |
| `dwc2` (`usb@ff400000`) | `compatible = "amlogic,meson-g12a-usb", "snps,dwc2"`, `reg` 0xFF40_0000 size 0x4_0000, SPI 31 (INTID 63) level-high, `clocks = <&clkc CLKID_USB1_DDR_BRIDGE>` "otg" (HHI_GCLK_MPEG2 bit 8), `phys = <&usb2_phy1>`, **`dr_mode = "peripheral"`** (device-only controller), FIFO sizes rx 192 / np-tx 128 / tx 128,128,16,16,16. No own `status` (follows parent) |
| `dwc3` (`usb@ff500000`) | `compatible = "snps,dwc3"`, `reg` 0xFF50_0000 size 0x10_0000 (xHCI capability registers at offset 0), SPI 30 (INTID 62) level-high, **`dr_mode = "host"`**, quirks `snps,dis_u2_susphy_quirk`, `snps,quirk-frame-length-adjustment = <0x20>`, `snps,parkmode-disable-ss-quirk` |
| `usb2_phy0` (`phy@36000`) | `compatible = "amlogic,g12a-usb2-phy"`, `reg` 0xFF63_6000 size 0x2000, `clocks = <&xtal>` "xtal", `resets = <&reset RESET_USB_PHY20>` (id 48) "phy"; M5: `phy-supply = <&dc_in>` |
| `usb2_phy1` (`phy@3a000`) | same compatible, `reg` 0xFF63_A000 size 0x2000, reset `RESET_USB_PHY21` (id 49); M5: `phy-supply = <&vl_pwr_en>` (comment: "Enable the hub which is connected to this port") |
| `usb3_pcie_phy` (`phy@46000`) | `compatible = "amlogic,g12a-usb3-pcie-phy"`, `reg` 0xFF64_6000 size 0x2000, `clocks = <&clkc CLKID_PCIE_PLL>` "ref_clk" (assigned 100 MHz), `resets = <&reset RESET_PCIE_PHY>` (id 14), `#phy-cells = 1`. Shared with the (disabled) PCIe controller |
| `vl_pwr_en` | fixed 5 V regulator "VL_PWR_EN", `gpio = <&gpio GPIOH_6 GPIO_ACTIVE_HIGH>`, enable-active-high, not always-on: hub power |
| `usb-hub-hog` | under `&gpio`: GPIOH_4 output-high, line "usb-hub-reset" (hub reset must be high for the hub to appear) |

Wiring: the four USB 3.0 Type-A ports sit behind a VIA Labs **VL817** USB 3.0 hub (Banana Pi docs;
DT names GPIOH_4 "VL-RST_N", GPIOH_6 "VL-PWREN"). The hub's USB 2.0 side is on **PHY1**, which in
the glue is the OTG-capable port (`USB2_OTG_PHY = 1`) shared with the dwc2 device controller; the
hub's SuperSpeed side is on the USB3 combo PHY. USB-C is power input; Banana Pi uses it for the
Amlogic USB-burning (ROM USB device) mode; whether it carries data to PHY0 at run time is
**(unverified)**. No `vbus-supply` on the glue; per-port VBUS switching is not described in the DT
(**unverified**).

### Bring-up sequence for xHCI host at high speed (from Linux `dwc3-meson-g12a.c`,
`phy-meson-g12a-usb2.c`, `phy-meson-g12a-usb3-pcie.c`, `meson-ee-pwrc.c`)

Glue layout: U2P block for port i at 0xFFE0_9000 + i*0x20 (R0 at +0, R1 at +4); glue registers
USB_R0..R5 at 0xFFE0_9080 + 0x00..0x14.

1. Power domain USB (SM1): clear bit 17 of AO_RTI_GEN_PWR_SLEEP0 (0xFF80_00E8); wait 20 us;
   clear bits 31:30 of HHI_MEM_PD_REG0 (0xFF63_C100); wait 20 us; clear bit 17 of
   AO_RTI_GEN_PWR_ISO0 (0xFF80_00EC).
2. Clock: set HHI_GCLK_MPEG1 (0xFF63_C144) bit 26 (`usb_general`). For SuperSpeed the PCIe PLL
   must run at 100 MHz (HHI_PCIE_PLL_CNTL0 at HHI+0x98; follow Linux `g12a_pcie_pll` init table).
3. Pulse reset `RESET_USB` (id 34): write bit 2 to 0xFFD0_1008 (see section 11 for the reset
   controller).
4. For each USB2 port i = 0, 1, set U2P_R0.POWER_ON_RESET (bit 3); on port 1 also set
   ID_PULLUP (bit 4) and DRV_VBUS (bit 5); set U2P_R0.HOST_DEVICE (bit 0) = 1 for host on both;
   clear POWER_ON_RESET.
5. USB_R1 bits 24:19 (FLADJ_30MHZ) = 0x20. USB_R5: set ID_DIG_EN_0 (bit 4), ID_DIG_EN_1
   (bit 5), ID_DIG_TH (15:8) = 0xFF.
6. SuperSpeed only: USB_R3 set SSC_ENABLE (bit 0), SSC_RANGE (3:1) = 2, REF_SSP_EN (bit 13);
   wait 2 us; USB_R2 TX de-emphasis 3.5 dB (25:20) = 0x15, 6 dB (31:26) = 0x20; wait 2 us;
   USB_R1 set PORT_POWER_CONTROL_PRESENT (bit 17), TX_SWING_FULL (31:25) = 127.
7. Host role on the OTG port: clear USB_R0.U2D_ACT (bit 31) and USB_R4.P21_SLEEP_M0 (bit 1).
8. USB2 PHY init (each PHY): pulse its reset (id 48 / 49), wait 1 ms; clear R21 bit 2
   (OTG_ACA_EN); program the PHY PLL for 24 MHz x 20 / 1 = 480 MHz in R16 (M = 20, N = 1, LOAD,
   LOCK_LONG = 1, FAST_LOCK, EN, RESET), then R17 and R18 filter/loop values, wait 100 us,
   rewrite R16 without RESET; then tuning writes to R20, R4 (calibration 0xF/0xF/0xF, test
   bypass), R3 (disconnect threshold 3, HSDIC ref 1), R14 = 0, R13 (update PMA signals, min sync
   count 7). Exact values are in `phy_meson_g12a_usb2_init`; re-derive them there, do not guess.
9. USB3 PHY init (only for SuperSpeed): pulse reset id 14; PHY_R0 bits 6:5 = 3 (switch to USB3);
   several writes through the PHY's internal CR bus (PHY_R4/R5 handshake) for an SS-suspend
   workaround and RX/TX equalisation; PHY_R2 TX_VBOOST_LVL = 4; PHY_R1 LOS bias 4, level 9.
10. Power the hub: drive GPIOH_6 high (`vl_pwr_en`) and keep GPIOH_4 high (hub out of reset).
11. Then the standard DWC3/xHCI host bring-up at 0xFF50_0000 (GCTL port-capability = host,
    core soft reset, xHCI HCRST, etc.).

Without step 9 and the PCIe PLL, the VL817 should still enumerate at high speed through PHY1
(**inference**: the glue skips step 6 when no USB3 PHY is listed). In OTG mode Linux reads the ID
level from USB_R5 bits 0/1 and may switch PHY1 to device mode; a host-only kernel should force
host as in steps 4 and 7.

U-Boot state at kernel entry: USB is only probed if something runs `usb start` (no preboot
`usb start`: `USE_PREBOOT` is not enabled in the defconfig) or distro boot falls through to the
`usb0` target. Neither the glue nor xHCI is removed by `bootm`. Assume an unknown state and do the
full sequence, including the resets.

## 6. Ethernet

| Property | Value |
|---|---|
| Path / label | `/soc/ethernet@ff3f0000` (`ethmac`) |
| `compatible` | `"amlogic,meson-g12a-dwmac", "snps,dwmac-3.70a", "snps,dwmac"` |
| `reg` | MAC 0xFF3F_0000 size 0x1_0000; PRG_ETH glue 0xFF63_4540 size 0x8 |
| `interrupts` | SPI 8 (INTID 40) level-high, `"macirq"` |
| `clocks` | "stmmaceth" `CLKID_ETH` (HHI_GCLK_MPEG1 bit 3), "clkin0" `FCLK_DIV2`, "clkin1" `MPLL2`, "timing-adjustment" `FCLK_DIV2` |
| FIFOs | `rx-fifo-depth = <4096>`, `tx-fifo-depth = <2048>` |
| `power-domains` | `<&pwrc PWRC_SM1_ETH_ID>` (memory PD only: clear HHI_MEM_PD_REG0 bits 3:2) |
| status on M5 | `okay`, `phy-mode = "rgmii-txid"`, `phy-handle = <&external_phy>`, pins `eth_pins` + `eth_rgmii_pins` (GPIOZ_0..13; Z_14 = PHY IRQ, Z_15 = PHY reset) |
| MDIO | `mdio0` (`snps,dwmac-mdio`) inside the MAC, muxed by `eth_phy: mdio-multiplexer@4c000` (`"amlogic,g12a-mdio-mux"`, 0xFF64_C000 size 0xA4, clocks `CLKID_ETH_PHY`, xtal, `MPLL_50M`). Child `mdio@0` = external bus, `mdio@1` = internal 10/100 PHY (`ethernet-phy@8`, SPI 9) not used |
| PHY | `ext_mdio/ethernet-phy@0`: Realtek RTL8211F (comment ID 0x001CC916), MDIO address 0, `max-speed = <1000>`, interrupt via `gpio_intc` `IRQID_GPIOZ_14`, level-low |
| PHY reset | not in the Linux DT. U-Boot's DT adds `snps,reset-gpio = GPIOZ_15` (active-low, open-drain), delays 0 / 10 000 / 1 000 000 us |
| MAC address | none in DT; U-Boot generates one (section 9) |

RGMII delays: `rgmii-txid` means the PHY adds the TX clock delay. No `rx-internal-delay-ps` /
`amlogic,rx-delay-ns`, so `dwmac-meson8b` programs no MAC-side RX delay and clears the PRG_ETH0
TX delay field (bits 6:5). PRG_ETH0 (0xFF63_4540): bit 0 RGMII mode, 2:0 PHY interface select,
6:5 TX delay (2 ns steps), 13 ADJ_ENABLE, 14 ADJ_SETUP, 19:15 ADJ_DELAY, 24:20 ADJ_SKEW; bit 10
RGMII TX clock enable, 9:7 / 4 the 250 MHz clock divider/select. PRG_ETH1 (0xFF63_4544) 19:16
RX clock delay in 200 ps steps (only on SoCs that have it). Who provides the RX delay on the M5
(PHY default or PCB) is **(unverified)**.

## 7. Display (`simple-framebuffer`)

### DT nodes (in `/chosen`, `#address-cells = 2`, `#size-cells = 2`, `ranges`)

| Label / name | `compatible` | `amlogic,pipeline` | default `status` | other |
|---|---|---|---|---|
| `simplefb_cvbs: framebuffer-cvbs` | `"amlogic,simple-framebuffer", "simple-framebuffer"` | `"vpu-cvbs"` | `disabled` | `clocks` `CLKID_HDMI`, `CLKID_HTX_PCLK`, `CLKID_VPU_INTR`; `power-domains = <&pwrc PWRC_SM1_VPU_ID>` |
| `simplefb_hdmi: framebuffer-hdmi` | same | `"vpu-hdmi"` | `disabled` | same |

No `reg`, `width`, `height`, `stride` or `format` in the source DT; U-Boot adds them.

### What mainline U-Boot does (bananapi-m5_defconfig)

Config: `CONFIG_VIDEO=y`, `CONFIG_VIDEO_MESON=y`, `CONFIG_VIDEO_DT_SIMPLEFB=y`, 8/16 bpp disabled
(32 bpp only), `SYS_WHITE_ON_BLACK`, splash screen. `stdout`/`stderr` = `vidconsole,serial`, so
the VPU is probed at every boot.

1. When: at U-Boot start-up (VPU probe after relocation). HDMI must be connected at power-on: the
   HDMI driver polls HPD for 1 s (10 x 100 ms). U-Boot does not hot-plug.
2. Mode: EDID is read; the first detailed timing that passes `meson_venc_hdmi_supported_mode`
   is used: progressive only, 640 <= width <= 1920, 480 <= height <= 1200. If HPD, EDID or
   enabling fails, it falls back to **CVBS 720x576** (PAL, interlaced) on the composite output.
3. Memory: fb_size = ALIGN(width x height x 4 + 64 KiB, 4 KiB); base = end of usable RAM -
   fb_size (top of `bi_dram[0]`). For 1920x1080 on a 4 GiB board: 0x7F_9000 bytes at
   0xF480_7000 (computed from the formula, **unverified on hardware**).
4. At `booti`, in `ft_board_setup` (`OF_BOARD_SETUP=y`): finds the `amlogic,simple-framebuffer`
   node whose `amlogic,pipeline` is `vpu-hdmi` (or `vpu-cvbs` if the CVBS fallback was taken),
   shrinks the `/memory` node to [start, end - fb_size) (the framebuffer is excluded from RAM, not
   put in `/reserved-memory` or `/memreserve/`, so it can be ioremapped), and sets `reg = <base
   size>`, `width`, `height`, `stride = width x 4`, `format = "x8r8g8b8"`, `status = "okay"` and
   renames the node `framebuffer@<base>`. If no matching node exists in the tree being booted, it
   adds a `/memreserve/` for the framebuffer instead.
5. The VPU driver has `DM_FLAG_LEAVE_PD_ON`, so the VPU power domain stays on and scan-out keeps
   running after the jump (**inference**).

Consequence for RustPi: the existing `simple-framebuffer` driver must also match the compatible
list above (first entry `amlogic,simple-framebuffer`) and pick the node with `status = "okay"`;
the memory at `reg` is outside `/memory`. If the kernel is booted with a DT file that lacks the
`/chosen` framebuffer nodes, no framebuffer is described.

## 8. Power: reset and power-off

| Operation | Mechanism |
|---|---|
| Reset | PSCI `SYSTEM_RESET` via SMC to BL31 (PSCI 1.0). Linux has no other restart handler in the M5 DT. |
| Power-off | PSCI `SYSTEM_OFF`. What BL31/BL30 do on this board (true off vs. low-power halt; the 5 V input stays on) is **(unverified)**. |
| Watchdog | `watchdog@f0d0`: `"amlogic,meson-gxbb-wdt"`, 0xFFD0_F0D0 size 0x10, `clocks = <&xtal>`, no interrupt. Registers (Linux `meson_gxbb_wdt.c`, measured on the M2 Pro): CTRL +0 (bit 18 enable, 21 system reset, 24/25 clock and divider on, 17:0 divider = 24 MHz / 1000), TCNT +8 (15:0 expiry in ms, 31:16 the running count), RSET +0xC (any write restarts the count). Used by the kernel only with `wdt=` (below). |
| Board | Reset, Power and "U-boot" buttons (Banana Pi spec); SW4 next to the 40-pin header held at power-on enters USB burning mode. |

## 9. Boot chain and kernel hand-off

### Chain

BootROM (mask ROM) -> BL2 (Amlogic, initialises LPDDR4 using the `ddr*_*.fw`/`piei.fw`/
`aml_ddr.fw` blobs) -> BL30 + BL301 (SCP firmware on the AO M3/M4 core) -> BL31 (`bl31.img`,
Amlogic's ARM Trusted Firmware, closed source for SM1) -> optional BL32 -> BL33 = mainline U-Boot
(`TEXT_BASE` 0x0100_0000, initial SP 0x2000_0000). All blobs are signed/packed with
`aml_encrypt_g12a` into `u-boot.bin.sd.bin`. Blobs for this board: LibreELEC `amlogic-boot-fip`
directory `bananapi-m5` (acs.bin, bl2.bin, bl30.bin, bl301.bin, bl31.img, the DDR firmware files,
aml_encrypt_g12a); Armbian uses Dangku's fork of that repository.

### CPU state at kernel entry (U-Boot `booti`)

| Item | Value |
|---|---|
| Exception level | **EL2**, AArch64 (boot log above). U-Boot's `armv8_switch_to_el2` only changes EL when running at EL3; at EL2 it branches straight to the kernel. `ARMV8_SWITCH_TO_EL1` is not set. |
| Registers | x0 = physical address of the (final, fixed-up) DTB; x1 = x2 = x3 = 0 |
| MMU / caches | `cleanup_before_linux`: interrupts masked, I-cache disabled and invalidated, D-cache flushed and disabled, MMU off |
| Secondary CPUs | held in BL31, started with PSCI `CPU_ON` |

### Load addresses (`include/configs/meson64.h`, all boards of the family)

| Variable | Value |
|---|---|
| `kernel_addr_r` | 0x0808_0000 |
| `fdt_addr_r` | 0x0800_8000 |
| `ramdisk_addr_r` | 0x1300_0000 |
| `scriptaddr` | 0x0800_0000 |
| `pxefile_addr_r` | 0x0108_0000 |
| `fdtoverlay_addr_r` | 0x0100_0000 |
| `kernel_comp_addr_r` / `kernel_comp_size` | 0x0D08_0000 / 0x200_0000 (for compressed `Image.gz` etc.) |
| `loadaddr` (`CONFIG_SYS_LOAD_ADDR`) | 0x0100_0000 |
| `fdtfile` | `amlogic/meson-sm1-bananapi-m5.dtb` |

### What `booti_setup` does with the RustPi image header

Header: `text_offset` = 0, `image_size` covers .bss, `flags` = 0xA (bit 0 = 0 little-endian,
bits 2:1 = 01 4 KiB pages, bit 3 = 1 "place anywhere").

- Magic 0x644D5241 checked at offset 0x38.
- Bit 3 set, so dst = load address - text_offset = load address. Relocated address =
  ALIGN_UP(dst, 2 MiB) + text_offset.
- With the default `kernel_addr_r` = 0x0808_0000: the image **is moved** to **0x0820_0000**
  (memmove of `image_size` bytes; message "Moving Image from 0x8080000 to 0x8200000"). The entry
  point is 0x0820_0000, 2 MiB aligned. If the file is loaded at a 2 MiB-aligned address it is not
  moved.
- The destination is then reserved in U-Boot's LMB; it must not overlap the BL31/BL32 no-map
  region (0x0500_0000..0x072F_FFFF; not a problem at 0x0820_0000) or the ramdisk at 0x1300_0000
  (limits image_size to 0x0AE0_0000 with the default addresses).
- Compressed images (gzip/lz4/...) are first decompressed via `kernel_comp_addr_r`.

### DT fixups before the jump (`image_setup_libfdt`, in order)

1. The FDT is relocated (copied, 4 KiB aligned) near the top of usable RAM unless `fdt_high` is
   set (it is not set in the meson environment). Use x0, never `fdt_addr_r`.
2. `/chosen`: `kaslr-seed` (8 bytes from the hardware RNG, only if absent/zero), `bootargs` from
   the `bootargs` env variable (set by extlinux `append`), `u-boot,version`. `stdout-path` is
   left as in the DT.
3. `/memory`: `reg` rewritten to bank 0 = [0, get_effective_memsize()) where the size is read
   from AO_SEC_GP_CFG0 (0xFF80_0240) bits 31:16 in MiB, capped at **0xF500_0000** (the
   0xF500_0000..0xFFFF_FFFF window is MMIO). For a 4 GiB board: 0x0..0xF4FF_FFFF.
4. `local-mac-address` / `mac-address` on the node behind alias `ethernet0` from `ethaddr`.
   `ethaddr` is generated at start-up (`misc_init_r`) from a CRC of the SoC serial number read
   through the secure monitor: locally administered, unicast (first byte has bit 1 set).
5. `ft_board_setup`: `/memreserve/` entries for BL31 and BL32 from AO_SEC_GP_CFG3 (0xFF80_024C:
   bits 31:16 BL31 size in KiB, 15:0 BL32 size in KiB), AO_SEC_GP_CFG5 (0xFF80_0254, BL31 base),
   AO_SEC_GP_CFG4 (0xFF80_0250, BL32 base), each only if non-zero; then the simple-framebuffer
   fixup of section 7 (which shrinks `/memory` again).
6. `linux,initrd-start` / `linux,initrd-end` in `/chosen` plus a `/memreserve/` for the initrd,
   when an initrd was given.

AO_SEC_GP_CFG0 bits 3:0 also give the boot device (0 reserved, 1 eMMC, 2 NAND, 3 SPI, 4 SD,
5 USB); U-Boot exports it as `boot_source`.

## 10. Booting from a card

### Boot device order (Amlogic G12/SM1 BootROM)

POC pins BOOT_4/BOOT_5/BOOT_6. Production default 1/1/1: **eMMC, then SD, then USB device**.
The BootROM looks for the FIP at sector 1 (byte offset 512) of the eMMC user area, then the
boot0 and boot1 hardware partitions, then the SD card. Banana Pi: "The SOC rom first boot media is
emmc, so board can't bootup from SDcard if the emmc is bootable with any image flashed." A
factory eMMC (Android, vendor U-Boot 2015.01) therefore blocks SD boot. Ways around it:

- Erase the eMMC bootloader: from Android, `fastboot erase bootloader`, `bootloader-boot0`,
  `bootloader-boot1`; or at the vendor U-Boot prompt (press Esc at power-on) `amlmmc erase 1`
  (Banana Pi procedure).
- Put mainline U-Boot on the eMMC instead: its distro boot scans `mmc0` (the SD card) before
  `mmc1` (eMMC), so a card with an `extlinux.conf` still wins for the OS.
- USB recovery: hold SW4 at power-on (USB burning mode; `pyamlboot` can load U-Boot over USB).
  An HDMI EEPROM dongle answering at I2C 0x52 with `boot@SDC` at offset 0xF8 forces SD boot.

### Card layout for mainline U-Boot

- MBR partition table (the FIP occupies sector 1 onwards, which collides with GPT).
- Write `u-boot.bin.sd.bin`: bytes 0..439 into sector 0 (boot-code area, keeps the partition
  table; Armbian writes 442 bytes), then the rest from sector 1 (`dd bs=512 skip=1 seek=1`).
- First partition must start after the FIP. The FIP size was not measured; starting the first
  partition at sector 8192 (4 MiB) is a safe choice (**exact minimum unverified**).

### Armbian (board `bananapim5`)

U-Boot mainline `bananapi-m5_defconfig` at tag v2024.07 (Armbian patches), FIP from
Dangku/amlogic-boot-fip `bananapi-m5`. Boot by **`boot.scr`** compiled from
`boot-meson64.cmd`, found by distro boot under the `/boot/` prefix. The script overrides
`kernel_addr_r` = 0x3400_0000, `fdt_addr_r` = 0x0408_0000, `scriptaddr` = 0x3200_0000, reads
`${prefix}armbianEnv.txt`, then loads `${prefix}uInitrd`, `${prefix}Image`,
`${prefix}dtb/${fdtfile}` (`fdtfile` = `amlogic/meson-sm1-bananapi-m5.dtb`), applies overlays
from `${prefix}dtb/amlogic/overlay/` and runs `booti`. Default `rootdev=/dev/mmcblk1p1`,
`rootfstype=ext4`, console `ttyAML0`. Partition layout: a single ext4 root partition containing
`/boot` (**unverified for current images**; the script assumes partition 1 and ext4).

### U-Boot distro boot (bananapi-m5_defconfig)

`ARCH_MESON` implies `DISTRO_DEFAULTS`, so `BOOTSTD_BOOTCOMMAND` is off and
`bootcmd = "run distro_bootcmd"` (the script-based distro boot, not `bootflow scan`).

`boot_targets` = `romusb usbdfu mmc0 mmc1 mmc2 usb0` then `pxe dhcp` when networking commands are
built (**pxe/dhcp presence unverified**). `romusb`/`usbdfu` only act when `boot_source` is `usb`.
U-Boot's own DT deletes the `mmc*` aliases; devices are numbered in DT order of enabled
controllers, so `mmc0` = SD (`sd_emmc_b`), `mmc1` = eMMC (`sd_emmc_c`) (**inferred**).

Per device: partitions with the MBR bootable flag (`part list -bootable`), else partition 1; the
partition must have a filesystem U-Boot recognises (FAT, ext2/ext4). For each partition:

1. For prefix in `/` then `/boot/`:
   a. `${prefix}extlinux/extlinux.conf` (if present: `sysboot`; on failure prints
      "EXTLINUX FAILED: continuing...").
   b. `${prefix}boot.scr.uimg`, then `${prefix}boot.scr` (loaded to `scriptaddr`, `source`d).
2. Then EFI: load `${fdtfile}` from `/`, `/dtb/` or `/dtb/current/` to `fdt_addr_r` if found;
   `bootefi bootmgr`; then `efi/boot/bootaa64.efi` with that DT or U-Boot's own DT
   (EFI support assumed enabled, **unverified**).

extlinux keys (`boot/pxe_utils.c`): `kernel` / `linux` = file loaded to `kernel_addr_r`;
`initrd` = file loaded to `ramdisk_addr_r` (passed as `addr:size`); `fdt` / `devicetree` = DT
file loaded to `fdt_addr_r` (load failure skips the label); `fdtdir` / `devicetreedir` = loads
`<dir>/${fdtfile}`, i.e. `<dir>/amlogic/meson-sm1-bananapi-m5.dtb` (failure falls through);
`append` = sets `bootargs` (with `${var}` expansion); also `fdtoverlays`, `kaslrseed`, `menu`,
`timeout`, `default`, `label`. Absolute paths are relative to the partition root; relative paths
are relative to the directory holding `extlinux.conf`. If neither `fdt` nor `fdtdir` is given:
`${fdt_addr}` (not set on meson), else **`${fdtcontroladdr}` = U-Boot's own control DT**. That
tree is the upstream BPI-M5 DT plus U-Boot changes: no `mmc0/1/2` aliases, MMC compatible
`"amlogic,meson-sm1-mmc"` only, `vpu` with a third `reg` (0xFF63_8000 "dmc"), `hdmi_tx` with a
second `reg`, `ethmac` PHY-reset GPIO properties. The image is booted with `bootm` if it is a
legacy/FIT image, else `booti`. Without `append`, `bootargs` stays as in the environment (empty by
default).

## 11. Other controllers (for later)

| Node (label) | `compatible` | Address | Notes |
|---|---|---|---|
| `hhi` sysctrl / `clkc` | `"amlogic,meson-gx-hhi-sysctrl", "simple-mfd", "syscon"` / `clkc` overridden to `"amlogic,sm1-clkc"` | 0xFF63_C000 (0x400) | Gates: HHI_GCLK_MPEG0 0xFF63_C140, MPEG1 0x144, MPEG2 0x148, OTHER 0x150; HHI_MEM_PD_REG0 0xFF63_C100; HHI_SD_EMMC_CLK_CNTL +0x264 |
| `pwrc` | `"amlogic,meson-sm1-pwrc"` (child of `hhi`, uses `rti` syscon) | - | AO_RTI_GEN_PWR_SLEEP0 0xFF80_00E8, ISO0 0xFF80_00EC; SM1 domain bits: VPU 8, NNA 16, USB 17, PCIe 18, GE2D 19 |
| `rti` sysctrl / `clkc_AO` | `"amlogic,meson-gx-ao-sysctrl", "simple-mfd", "syscon"` / `"amlogic,meson-g12a-aoclkc"` | 0xFF80_0000 (0x100) | AO clocks and AO resets (`#reset-cells = 1`) |
| `sec_AO` | `"amlogic,meson-gx-ao-secure", "syscon"` | 0xFF80_0140 (0x140) | chip ID; AO_SEC_GP_CFG0..5 at 0xFF80_0240..0254 |
| `reset` | `"amlogic,meson-axg-reset"` | 0xFFD0_1004 (0x9C) | 256 lines. Pulse: write BIT(id % 32) to 0xFFD0_1004 + (id / 32) * 4. Level: base + 0x7C + (id / 32) * 4, active-low. IDs: PCIE_PHY 14, USB 34, ETHERNET 43, SD_EMMC_A/B/C 44/45/46, USB_PHY20/21 48/49 |
| `periphs_pinctrl` / `gpio` | `"amlogic,meson-g12a-periphs-pinctrl"` | bank regs: gpio 0xFF63_4440 (0x4C), pull 0xFF63_44E8 (0x18), pull-enable 0xFF63_4520 (0x18), mux 0xFF63_46C0 (0x40), drive 0xFF63_4740 (0x1C) | 86 GPIOs (banks Z, H, BOOT, C, A, X) |
| `ao_pinctrl` / `gpio_ao` | `"amlogic,meson-g12a-aobus-pinctrl"` | mux 0xFF80_0014 (0x8), drive 0xFF80_001C (0x8), gpio 0xFF80_0024 (0x14) | 15 GPIOs (GPIOAO_0..11, GPIOE_0..2) |
| `gpio_intc` | `"amlogic,meson-sm1-gpio-intc", "amlogic,meson-gpio-intc"` | 0xFFD0_F080 (0x10) | 8 channels routed to SPI 64..71 (INTID 96..103); `#interrupt-cells = 2` |
| `watchdog` | `"amlogic,meson-gxbb-wdt"` | 0xFFD0_F0D0 (0x10) | xtal clock, no IRQ |
| `saradc` | `"amlogic,meson-g12a-saradc", "amlogic,meson-saradc"` | 0xFF80_9000 (0x48) | SPI 200 edge; `okay`, `vref-supply = vddao_1v8`; channel 2 = button SW3 (`adc-keys`) |
| `i2c2` | `"amlogic,meson-axg-i2c"` | 0xFFD1_D000 (0x20) | SPI 215; header pins 3 (GPIOX_17 SDA), 5 (GPIOX_18 SCL); disabled |
| `i2c3` | `"amlogic,meson-axg-i2c"` | 0xFFD1_C000 (0x20) | SPI 39; header pins 27 (GPIOA_14 SDA), 28 (GPIOA_15 SCL); disabled |
| `i2c_AO` | `"amlogic,meson-axg-i2c"` | 0xFF80_5000 (0x20) | SPI 195; disabled |
| `spicc0` | `"amlogic,meson-g12a-spicc"` | 0xFFD1_3000 (0x44) | SPI 81 level; header pins 19 (GPIOX_8 MOSI), 21 (X_9 MISO), 23 (X_11 CLK), 24 (X_10 SS0); disabled |
| `spicc1` | `"amlogic,meson-g12a-spicc"` | 0xFFD1_5000 (0x44) | SPI 90; disabled |
| `pwm_ab` | `"amlogic,meson-g12-pwm-v2", "amlogic,meson8-pwm-v2"` | 0xFFD1_B000 (0x20) | PWM_A pin 33 (GPIOX_6), PWM_B pin 32 (GPIOX_19); disabled |
| `pwm_ef` | same | 0xFFD1_9000 (0x20) | PWM_E pin 26 (GPIOX_16), PWM_F pin 15 (GPIOX_7); disabled |
| `pwm_cd` | same | 0xFFD1_A000 (0x20) | disabled |
| `pwm_AO_cd` | same | 0xFF80_2000 (0x20) | `okay`: drives VDDCPU (GPIOE_1). Do not touch |
| `pwm_AO_ab` | same | 0xFF80_7000 (0x20) | disabled |
| `uart_A` | `"amlogic,meson-g12a-uart", "amlogic,meson-gx-uart"` | 0xFFD2_4000 (0x18) | SPI 26; pins 8 (GPIOX_12 TX), 10 (X_13 RX), 29 CTS (X_14), 31 RTS (X_15) |
| `ir` | `"amlogic,meson-gxbb-ir"` | 0xFF80_8000 (0x20) | SPI 196; `okay` (GPIOAO_5) |
| LEDs `/leds` | `"gpio-leds"` | - | `led-green` GPIOAO_2 active-low (status); `led-blue` GPIOAO_11 active-low, trigger `heartbeat` |
| Buttons | `gpio-keys` SW1 = GPIOAO_3 active-low (`gpio_intc` IRQ, both edges); `adc-keys` SW3 on SARADC ch 2 | - | - |
| `pcie` | `"amlogic,g12a-pcie", "snps,dw-pcie"` | 0xFC00_0000 etc. | disabled (combo PHY used for USB3) |
| `hdmi_tx` | `"amlogic,meson-g12a-dw-hdmi"` | 0xFF60_0000 (0x1_0000) | SPI 57 edge; `okay` |
| `vpu` | `"amlogic,meson-g12a-vpu"` | 0xFF90_0000 (0x10_0000), HHI 0xFF63_C000 (0x1000) | SPI 3 |

40-pin header power pins: 1, 17 = 3.3 V; 2, 4 = 5 V; 6, 9, 14, 20, 25, 30, 34, 39 = GND. The
other header GPIOs: 7 GPIOX_5, 11 X_3, 13 X_4, 16 X_0, 18 X_1, 22 X_2 (SDIO group), 12 GPIOAO_8,
35 AO_7, 36 GPIOH_5, 37 AO_9, 38 AO_10, 40 AO_4 (TDM/I2S group).

## What the kernel must not assume

| Assumption (Pi 3 / QEMU virt) | BPI-M5 reality |
|---|---|
| PL011 or 8250 console | Amlogic UART (`amlogic,meson-*-uart`), own register map, 64-byte FIFO, edge-triggered SPI 193 |
| RAM starts above a hole / at 0x4000_0000 | RAM at physical 0; 0x0500_0000..0x072F_FFFF is firmware (`no-map`); more holes come as `/memreserve/` from U-Boot |
| `/memory` in the DTB file is correct | The DTB says 1 GiB; only the U-Boot-patched tree is right (up to 0xF500_0000, minus the framebuffer) |
| DT CPU `reg` == MPIDR affinity | DT `reg` 0..3, hardware MPIDR Aff1 = 0..3 (0x000/0x100/0x200/0x300) |
| Kernel loaded where the file was placed | `booti` moves a "place anywhere" image up to the next 2 MiB boundary (0x0808_0000 -> 0x0820_0000) |
| DTB at `fdt_addr_r` | DTB relocated near the top of RAM; only x0 is authoritative |
| Spin-table SMP (Pi 3) | PSCI 1.0 over SMC, entered at EL2 |
| `snps,dwc2` = USB host (Pi 3) | Here `snps,dwc2` is a **device-only** controller (`dr_mode = "peripheral"`); the host is `snps,dwc3` (xHCI) behind an Amlogic glue, a power domain, two custom USB2 PHYs and a hub that needs GPIO power/reset |
| Devices are powered and clocked at boot | SM1 power domains (USB, ETH memory, VPU) and HHI clock gates may be off; drivers must enable them |
| `simple-framebuffer` node is plain | First compatible is `amlogic,simple-framebuffer`; node exists only when U-Boot filled it (HDMI at power-on, else CVBS 720x576); FB memory lies outside `/memory` |
| MMC is SDHCI / bcm2835-sdhost | Amlogic descriptor-based controller; compatible differs between Linux DT (`meson-axg-mmc`) and U-Boot DT (`meson-sm1-mmc`) |
| Interrupt specifiers follow one controller | GPIO interrupts go through `gpio_intc` (2-cell specifiers, 8 channels to SPI 64..71) |
| Peripherals at bus addresses with `ranges` translation (Pi 3) | 1:1 `ranges` everywhere, but nested buses (`/soc/bus@ff600000/bus@30000/...`): offsets must be summed |
| Firmware mailbox for display/power (Pi 3) | No mailbox; secure-monitor SMC (`amlogic,meson-gxbb-sm`) only for efuse/serial |

## Port status

As of 2026-12-10, nothing below has run on the board yet.

| Area | State |
|---|---|
| Generic safety | Probes honour `status` (node and ancestors); the DWC2 host driver skips `dr_mode = "peripheral"`; `no-map` memory is left out of the early map and the direct map; no Raspberry Pi DMA alias without `dma-ranges` |
| Console | `console/meson.rs`: attach without FIFO reset or REG5 write, MISC thresholds TX 32 / RX 1, TX_INT_EN only while the drain thread waits with the FIFO full, a 20 ms timeout as a net for a transmit interrupt that never comes, the drain thread kicked by pending SPI 193 at the GIC. Early console: the UART page mapped right after the early map is narrowed |
| Entropy | `drivers/meson_rng.rs`: gate HHI_GCLK_MPEG0 bit 12 set and read back; every 32 bytes = SHA-256 of 64 paced, health-checked words; not registered if the first sample fails. Its boot line says whether the gate was already on |
| Card | `cargo xtask bpi-m5-sd`: `extlinux/extlinux.conf` + `rustpi/Image` + `rustpi/system.img` for a card with mainline U-Boot; U-Boot's own device tree |
| Display | `drivers/meson_vpu.rs` on `vibe-vpu` takes over the picture U-Boot set up (HDMI at power-on; no mode setting): **seen working** at 1280x720, with page flips in the vertical-sync interrupt (59.88 Hz measured, the canvas write over on line 0 of the frame) and a cacheable shadow for clients. No hardware cursor, video plane or resolution switch yet. The `simple-framebuffer` driver remains the fallback (`vpu=off`). Details: `bpi-m5-display-video.md` |
| USB | Platform bring-up (`drivers/dwc3.rs`, `meson_usb.rs`, `meson_pwrc.rs`, `meson_reset.rs`, `meson_gpio.rs`: power domain, clock, resets, glue, both USB2 PHYs, hub power and reset, DWC3 core in host mode) and the xHCI driver (`drivers/usb/xhci/`) **seen working on a BPI-M2 Pro**: the on-board hub, a full-speed keyboard and mouse receiver behind its transaction translator, the WiFi module. Storage, hot plug and external hubs are proven on QEMU's `qemu-xhci` only |
| SD and eMMC | `drivers/meson_mmc.rs` on `vibe-mmc`: **seen working on a BPI-M2 Pro** (the SD card 4-bit at 25 MHz, the eMMC 8-bit at 50 MHz, read self-check passed on both; on the card image's first boot the data partition was grown from 64 MiB to 14640 MiB and formatted as `/data`, and files written there, 14 MiB of them checked by checksum, were intact after a reboot). The eMMC has only been read (no data partition on it). Details: `bpi-m5-net-mmc.md` |
| Ethernet | `drivers/dwmac/` on `vibe-gmac`: **seen working on a BPI-M2 Pro at 100 Mbit/s** (DHCP, DNS, NTP, a 13 MiB HTTP download checked by gzip's CRC twice with no drop or retransmission, HTTPS). Gigabit not seen (the bench cable does not carry it). Details: `bpi-m5-net-mmc.md` |
| Not started | general GPIO/pinctrl, header buses, sound, video decoding, the real-time clock, WiFi (RTL8821CU on USB, on the M2 Pro) |

### Seen on a BPI-M2 Pro (2026-12-10, U-Boot 2024.07 from Armbian's BPI-M5 image, M5 device tree)

Entry at EL2, kernel at 0x0820_0000, device tree at 0x3F20_2000 and initrd at 0x3F21_8000 (U-Boot
says "DRAM: 1 GiB (effective 2 GiB)" and relocates below 1 GiB). `/memory` gives 2044 MiB; the
two `no-map` ranges 0x0500_0000..0x0530_0000 and 0x0530_0000..0x0730_0000 are left unmapped.
GICv2 with 256 lines, timer 24 MHz, PSCI over SMC: all four CPUs start with the device tree's
`reg` values (1, 2, 3). The Amlogic UART works for output (no transmit-interrupt timeout) and
input; the early console attaches before `mm::init`. The RNG's clock gate was on. U-Boot's
framebuffer: 1280x720 `x8r8g8b8` at 0x7FC6_C000, outside `/memory`; first desktop frame at 1.3 s.
USB: the power domain was **off** at hand-over (the clock gate on); DWC3 3.20a, host-only; xHCI
1.10 with 64 slots, 3 root ports (USB 2: 1..2, USB 3: 3), one interrupter, one scratchpad
buffer, 32-bit addressing only, 64-byte contexts, no port power control, a Legacy Support
capability; root port 1 reads PORTSC 0x000206e1 (connected, link Polling) within 1.5 s of the
hub's reset release.

With the xHCI driver (same board, same day): the controller runs on its level interrupt (INTID
62) with rings in uncached memory; root port 1 resets to high speed (PORTSC 0x00200e03) and is
the on-board hub `2109:2817` (VIA VL817, 4 ports; its SuperSpeed half on root port 3 never
connects, as the USB3 PHY is left alone). Behind it: hub port 1, a wireless keyboard and mouse
receiver at full speed through the hub's transaction translator (two HID interfaces, polled every
8 ms, registered as `input0` keyboard and `input1` mouse); hub port 2, `0bda:c820` at high speed, the M2 Pro's
on-board WiFi and Bluetooth module (RTL8821CU; no driver). Every command succeeded on the first
boot; from the hub's reset release to the keyboard being usable takes about 2 s.

To settle on the first boots (from the serial log): entry at EL2; the `/memory` range and the
reservations U-Boot passes; `CNTFRQ_EL0`; whether PSCI `CPU_ON` takes the device tree's CPU
`reg` values (4 CPUs online); whether the UART's transmit interrupt comes (no "transmit interrupt
did not come" warning) and input works; the RNG's "clock gate was on/off" line; the
framebuffer address and whether the picture survives.

## Watchdog and stall reports (`wdt=`, `kernel/src/stall.rs`, `drivers/meson_wdt.rs`)

Off by default. `wdt=SECONDS[,limit=S][,report=MS][,test=S]` on the kernel command line:

- The SoC watchdog (section 8) is armed for SECONDS (1..65: its count is 16 bits of milliseconds),
  taking over whatever U-Boot armed. Every online CPU arms a one-shot timer of its own every 100 ms
  and records a heartbeat in its callback; each callback services the watchdog (one write to RSET)
  only while every CPU's heartbeat is younger than `report` (default 500 ms). A CPU that stops
  taking interrupts (masked in a spin, stuck in a handler, stalled on a bus access that never
  completes) stops the servicing: the board resets SECONDS later and comes back on its own.
- `limit=S`: the servicing stops at S seconds of uptime (a bench run nobody reboots still ends).
  `test=S`: at S seconds the last CPU masks interrupts and spins forever (the whole chain).
- Without a watchdog in the tree (QEMU, the Raspberry Pi) the option gives the reports only.

**The stall report.** The first CPU that sees another's heartbeat older than `report` writes it,
straight to the UART (around the console's ring and lock, which the stopped CPU may hold) when the
watchdog is armed, else through the log. Seen with `wdt=10,test=25` on the M2 Pro:

```
[  25.483763 W0] stall: cpu3 stopped: no heartbeat for more than 500 ms (seen by cpu0); the state of every CPU follows
[  25.488521 W0] stall: cpu0 alive: heartbeat 0 ms ago; no lock or guard holds interrupts masked; in interrupt 27 for 0 ms; thread 'idle/0' (tid 1)
[  25.501373 W0] stall: cpu0 last MMIO (physical, latest first): w 0xff803000 (0 us ago); r 0xff80300c (0 us ago); ...
[  25.585894 W0] stall: cpu3 STOPPED: heartbeat 501 ms ago; interrupts masked 483 ms ago at kernel/src/stall.rs:439; not in an interrupt; thread 'wdt-test' (tid 10)
[  25.600214 W0] stall: cpu3 last MMIO (physical, latest first): r 0xff80300c (483723 us ago); w 0xff803008 (483723 us ago); ...
[  25.621426 W0] stall: the watchdog is not serviced while cpu3 stays stopped: the board resets within 10 s (count now 139 ms); black box at 0x83d4000
```

Per CPU: the heartbeat's age; where a lock or `IrqGuard` last masked interrupts on it and how
long ago (`#[track_caller]` locations, recorded only while the option is on; sections masked by
the scheduler's raw `irq_save` or by exception entry show as "no lock or guard"); the interrupt
it is handling and since when; the thread it runs (read without a lock: a diagnostic); its last
six MMIO accesses with their physical addresses (an access that hangs the bus is the newest one,
or, for a posted write, one of the newest). A CPU that recovers is logged as "alive again" and
the servicing resumes.

**The black box.** The same facts are written as they change into 4400 bytes of the kernel image
mapped Normal non-cacheable (stores reach DRAM at once). DRAM keeps them across the watchdog reset:
after one, stop U-Boot's countdown and `md.q ADDR 0x226` (the address is in the `wdt:` boot line;
0x083D_4000 for the current image, it moves with the image). Little-endian `u64` words, version 1:
`magic` "RPSTALL1", `version`, counter `freq`, `kernel_va`/`kernel_pa` (the box's own addresses:
file names are kernel virtual addresses into the image's read-only data), `maps_n` and 64 ioremap
windows (virtual, physical, size), then 8 CPUs of 0x160 bytes: `beat`, `mask_ticks`, `mask_file`,
`mask_file_len`, `mask_line` (0: unmasked since), `irq` (+1, 0 none), `irq_ticks`, `tid`, `name`
(24 bytes), `mmio_n`, 16 MMIO entries (virtual address | 1 for a write, counter value). Counter
values are the raw counter, which on the board starts at power-on (U-Boot's seconds included).
Seen on the M2 Pro: the box read back intact after the reset, magic and all.

**Cost.** Off: one load and branch where a lock or guard masks interrupts, where it unmasks them,
per interrupt and per MMIO access; the flag read there sits alone in its cache line, so no write
to a neighbour (a lock word) makes those reads miss; and size: the release kernel image for the
board grew from 1 809 720 to 1 887 560 bytes (76 KiB, 4 %) with the hooks at every lock and MMIO
access and the locations of the locks. On: about ten uncached stores per masking
section and per interrupt and three per MMIO access, plus one timer interrupt per CPU every
100 ms. Not measured on the board beyond this: in a 25-minute film stress with it on, the Video app
counted no late picture among 26 232 shown.

**The stopped CPU's program counter.** No interrupt reaches a CPU running with PSTATE.I set: the
kernel masks with DAIF, the GIC-400 offers no priority-mask pseudo-NMI (that is GICv3), its FIQ
group 0 belongs to the secure world, and EL2 keeps no vectors after the drop to EL1 (routing
interrupts to an EL2 stub would put a trap on every interrupt and an emulated exception entry
into EL1). The external debug logic beside each core could sample a running core's PC (`EDPCSR`,
PC Sample-based Profiling) over the debug APB without interrupting it, and the M2 Pro allows
non-secure non-invasive debug (`DBGAUTHSTATUS_EL1` = 0xAF), but `MDRAR_EL1` reads 0: the SoC does
not say where its CoreSight ROM table is, the device tree has no CoreSight nodes, and probing guessed
debug addresses could itself hang the bus. So the report gives where interrupts were masked, the
interrupt and the MMIO ring instead of a PC (a measured attempt, taken out again).

## Sources

Linux (raw.githubusercontent.com/torvalds/linux/master/...):
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m5.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12-common.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/tty/serial/meson_uart.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/char/hw_random/meson-rng.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/host/meson-gx-mmc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/dwc3/dwc3-meson-g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/phy/amlogic/phy-meson-g12a-usb2.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/phy/amlogic/phy-meson-g12a-usb3-pcie.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac-meson8b.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/clk/meson/g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pmdomain/amlogic/meson-ee-pwrc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/reset/amlogic/reset-meson.c
- https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/plain/drivers/reset/amlogic/reset-meson-common.c
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/reset/amlogic,meson-g12a-reset.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson-g12a.c

U-Boot (raw.githubusercontent.com/u-boot/u-boot/master/...):
- https://raw.githubusercontent.com/u-boot/u-boot/master/configs/bananapi-m5_defconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/bananapi-m5.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/index.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/boot-flow.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/pre-generated-fip.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/include/configs/meson64.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/include/config_distro_bootcmd.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/lib/image.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/cmd/booti.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/cmd/sysboot.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/pxe_utils.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/image-fdt.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/fdt_support.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/fdt_simplefb.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/bootm.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/lib/bootm.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/lib/bootm-fdt.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/cpu/armv8/transition.S
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/cpu/armv8/cpu.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/board-common.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/board-g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/include/asm/arch-meson/g12a.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/include/asm/arch-meson/boot.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-sm1-bananapi-m5-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-sm1-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-g12-common-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/board/amlogic/u200/u200.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/serial/serial_meson.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/rng/meson-rng.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/rng/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vpu.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vpu.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_dw_hdmi.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_venc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/simplefb_common.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/usb/dwc3/dwc3-meson-g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/usb/host/xhci-dwc3.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/usb/Kconfig

Armbian (raw.githubusercontent.com/armbian/build/main/...):
- https://raw.githubusercontent.com/armbian/build/main/config/boards/bananapim5.conf
- https://raw.githubusercontent.com/armbian/build/main/config/sources/families/meson-sm1.conf
- https://raw.githubusercontent.com/armbian/build/main/config/sources/families/include/meson64_common.inc
- https://raw.githubusercontent.com/armbian/build/main/config/bootscripts/boot-meson64.cmd

Banana Pi and others:
- https://docs.banana-pi.org/en/BPI-M5/BananaPi_BPI-M5
- https://docs.banana-pi.org/en/BPI-M5_M2_Pro/GettingStarted_BPI-M5_M2_Pro
- https://forum.banana-pi.org/t/bpi-m5-with-armbian-system/11538 (BPI-M5 boot log: MPIDR, EL2, PSCI)
- https://api.github.com/repos/LibreELEC/amlogic-boot-fip/contents/bananapi-m5 (blob list)

## Not verified

- Which CPU_ON target values Amlogic BL31 accepts (DT `reg` 1..3 vs MPIDR 0x100..0x300).
  Hardware MPIDR comes from a 5.8.7 kernel log with a Banana Pi (not mainline) DT.
- `CNTFRQ_EL0` value (expected 24 MHz).
- GIC interrupt group/security configuration done by BL31; number of implemented SPIs.
- AO UART: STATUS FIFO-count fields, exact MISC threshold comparison semantics, CON2 voltage
  (3.3 V assumed), reset defaults of CONTROL bits 15..21 left by BL2.
- RNG: refill rate / entropy quality; gate state at kernel entry (inferred on).
- USB: whether the USB-C port carries data; VBUS switching on the Type-A ports; whether the
  VL817 enumerates at high speed without the USB3 PHY and PCIe PLL; power-domain state at entry;
  the BPI-M5 ID-pin level seen by the glue.
- Ethernet: where the RGMII RX delay comes from (PHY strap or PCB).
- Display: computed framebuffer address on real hardware; that scan-out survives the jump.
- PSCI `SYSTEM_OFF` behaviour on this board; watchdog register layout.
- FIP size on the card (minimum first-partition offset); Armbian's current partition layout.
- U-Boot `mmc0`/`mmc1` numbering (inferred from DT order after alias deletion); presence of
  `pxe`/`dhcp` targets and EFI boot in the built binary.
- Banana Pi wiki (wiki.banana-pi.org) was unreachable (HTTP 522); the docs.banana-pi.org pages
  were used instead. The schematic PDF was not read.
