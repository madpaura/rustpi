# USB host on Amlogic SM1 (BPI-M5 / BPI-M2 Pro): bring-up facts

Companion to `bpi-m5-port.md` (section 5 "USB", section 11 "Other controllers"). Target: a
USB 2.0-only xHCI host (keyboard, mouse, mass storage) on an S905X3 board. The user's board is a
**BPI-M2 Pro** running U-Boot built for the **BPI-M5**, so the kernel receives the M5 device
tree. Compiled 2026-12-10 from Linux mainline (master), U-Boot mainline (master), the Banana Pi
vendor kernel tree and Banana Pi's documentation. Facts are restated as numbers and identifiers;
no third-party code is reproduced. Items marked **(unverified)** were not confirmed in a primary
source and are collected in "Not verified" at the end; **(inference)** marks a conclusion drawn
from the code rather than stated by it.

Conventions: "RMW set/clear" = read-modify-write of only the named bits. Bit numbers are 0-based.
GIC INTID = SPI + 32. All registers are 32 bits wide and little-endian.

## 1. BPI-M2 Pro versus BPI-M5

### 1.1 Device trees (Linux mainline)

Both board files include the same `meson-sm1-bananapi.dtsi`, which includes `meson-sm1.dtsi`
(which includes `meson-g12-common.dtsi`). **Everything USB-related lives in the shared dtsi**:
`&usb { status = "okay"; }`, `usb2_phy0` with `phy-supply = <&dc_in>`, `usb2_phy1` with
`phy-supply = <&vl_pwr_en>`, the `vl_pwr_en` fixed regulator on GPIOH_6, the `usb-hub-hog` on
GPIOH_4, and the GPIO line names ("VL-RST_N" GPIOH_4, "VL-PWREN" GPIOH_6, "WiFi_3V3_1V8"
GPIOH_7). Neither board file touches any USB, GPIO or regulator node.

What the two board files contain:

| Item | `meson-sm1-bananapi-m2-pro.dts` | `meson-sm1-bananapi-m5.dts` |
|---|---|---|
| Root `compatible` / `model` | `"bananapi,bpi-m2-pro", "amlogic,sm1"` / "Banana Pi BPI-M2-PRO" | `"bananapi,bpi-m5", "amlogic,sm1"` / "Banana Pi BPI-M5" |
| `cvbs-connector` (composite video, linked to `cvbs_vdac_port`) | absent | present |
| Sound card `model` | "BPI-M2-PRO" | "BPI-M5" |
| Sound: DAI links | FRDDR A/B/C, TDM-B to HDMI (via `tohdmitx`), HDMI glue (5 links) | adds TODDR A/B/C (capture), TDM-C, internal audio codec `acodec` (line out, "Lineout" widget) (10 links) |
| Nodes set `okay` | `clkc_audio`, `frddr_a/b/c`, `tdmif_b`, `tdmout_b`, `tohdmitx` | the same plus `acodec` (`AVDD-supply = <&vddao_1v8>`), `tdmif_c`, `tdmin_a/b/c`, `tdmout_c`, `toacodec`, `toddr_a/b/c` |

So in mainline the M2 Pro tree is the M5 tree minus the analogue audio (internal codec, 3.5 mm
jack path, TDM-C, capture) and minus composite video. Nothing is added by the M2 Pro file.

Shared dtsi facts that matter for both boards (unchanged by either board file): `memory@0`
placeholder of 1 GiB (rewritten by U-Boot, see 1.3), buttons: `adc-keys` SW3 on SARADC channel 2
and `gpio-keys` SW1 on GPIOAO_3 (active low, both edges, label "UPDATE_KEY" in the line names);
LEDs: green GPIOAO_2 and blue GPIOAO_11 (both active low, blue = heartbeat); no WiFi/Bluetooth
node of any kind (no `sd_emmc_a` enable, no USB device node).

### 1.2 Hardware as Banana Pi documents it

| | BPI-M5 | BPI-M2 Pro |
|---|---|---|
| RAM | 4 GB LPDDR4 | 2 GB LPDDR4 |
| USB | 4x USB 3.0 Type-A "via VL817 hub controller"; USB-C = power input (and USB-burning/ADB device port) | 2x USB 3.0 host ports, 1x micro-USB OTG (USB-burning/ADB device port); DC jack for power |
| Hub | VIA Labs VL817 | Not named in the documentation **(unverified)**; see below |
| WiFi/BT | none on board (optional SDIO RTL8822CS board via 40-pin header, or USB dongle) | **Realtek RTL8821CU on board, USB** (not SDIO), WiFi 5 1x1 + BT 4.2 (U-Boot's board doc says BT 5.0) |
| Audio | 3.5 mm jack + HDMI | HDMI only |
| Buttons | Reset, Power, U-boot | Reset, Power, U-boot |
| LEDs | power status, activity | power status, activity |
| Size | Raspberry Pi 4B size | 65 x 65 mm, BPI-M2+ size |

Hub on the M2 Pro: Banana Pi's pages do not name the hub chip. Two USB 3.0 ports plus an on-board
USB WiFi chip on a SoC with one USB 3.0 PHY lane and two USB 2.0 PHYs imply a hub **(inference)**.
Both device trees written for the M2 Pro describe the same hub control as the M5:

- Linux mainline `meson-sm1-bananapi-m2-pro.dts` inherits the GPIOH_4 hog and the GPIOH_6
  `vl_pwr_en` regulator on `usb2_phy1` from the shared dtsi.
- Banana Pi's vendor kernel (`Dangku/Amlogic-linux`, used by `BPI-M5-bsp`):
  `meson64_bananapi_m2_pro.dts` **includes `meson64_bananapi_m5.dts`** and does not override the
  USB nodes or the `gpio-reset` node that pulses `usb_hub_en` (GPIOH_6) and `usb_hub_rst`
  (GPIOH_4) low for 100 ms and then releases them high.

So the hub's USB 2.0 upstream sits on **PHY1** (0xFF63_A000) and its power and reset are on
**GPIOH_6 and GPIOH_4 on both boards**, according to both trees. That the M2 Pro's hub is also a
VL817 is **(unverified)** (schematic not read: it is a Google Drive download).

The M2 Pro's vendor tree adds a node `wifi_usb` (`compatible = "amlogic,aml_usb_wifi"`) with
`power_on_pin = <&gpio_ao GPIOAO_3 GPIO_ACTIVE_HIGH>`. Mainline's shared dtsi uses **the same pin,
GPIOAO_3, as button SW1 (input, active low)**. Which is right for the M2 Pro is **(unverified)**.
Consequence: with either mainline tree (M5 or M2 Pro), nothing drives GPIOAO_3 high, so the
on-board RTL8821CU may stay unpowered and never appear on the hub. Keyboard, mouse and storage in
the Type-A ports are not affected.

Which SoC PHY the M2 Pro's micro-USB OTG port and the M5's USB-C port are wired to, and how they
share PHY1 with the hub (the DT puts the device-only `dwc2` controller on PHY1 as well), is
**(unverified)**.

### 1.3 Running an M2 Pro with the M5 device tree

USB, GPIO, regulators, Ethernet, SD, eMMC, UART, LEDs and buttons are described identically, so
for this work package **nothing differs**. What does differ:

- The M5 tree enables the internal audio codec, TDM-C and capture paths and the CVBS connector.
  On the M2 Pro these SoC blocks drive nothing (no jack, no CVBS) **(inference: harmless, SoC
  internal)**. RustPi does not use them.
- RAM size does not come from the tree: U-Boot rewrites `/memory` from AO_SEC_GP_CFG0
  (0xFF80_0240) bits 31:16 (MiB, written by the boot firmware), capped at 0xF500_0000 (see
  `bpi-m5-port.md` section 9). The value the M5 boot firmware reports on a 2 GB board should be
  checked once on the bench: the kernel must see `reg = <0 0 0 0x80000000>`, not 0xF500_0000
  **(unverified)**.

**Driving GPIOH_4 high and GPIOH_6 high on an M2 Pro is what mainline Linux does with the M2 Pro's
own tree** (same shared dtsi) and what the vendor M2 Pro tree does (inherited from the M5). GPIOH_4
and GPIOH_6 are not on the M2 Pro's 40-pin header (the header has GPIOH_5 only, pin 36). It is
safe as far as all three sources show.

### 1.4 U-Boot and Armbian

- Mainline U-Boot has its own configuration: `configs/bananapi-m2-pro_defconfig` (note: the board
  doc `doc/board/amlogic/bananapi-m2pro.rst` says `make bananapi-m2pro_defconfig`, a name that
  does not exist; the file is `bananapi-m2-pro_defconfig`). It differs from
  `bananapi-m5_defconfig` in two lines only: `CONFIG_DEFAULT_DEVICE_TREE =
  "amlogic/meson-sm1-bananapi-m2-pro"` and `CONFIG_IDENT_STRING = "bpi-m2-pro"`. The FIP
  (signed boot firmware) step uses `bananapi-m2pro` in LibreELEC's `amlogic-boot-fip`.
- Armbian: `config/boards/bananapim2pro.csc` (community-supported, `BOOTCONFIG =
  bananapi-m2-pro_defconfig`, `BOOT_FDT_FILE = amlogic/meson-sm1-bananapi-m2-pro.dtb`, U-Boot
  pinned at v2024.07, FIP from `Dangku/amlogic-boot-fip` directory `bananapi-m2-pro`).
  armbian.com/bananapim2pro/ lists the board as "Community" with downloadable images (rolling
  release, kernel "current", Ubuntu and Debian minimal/Xfce).

## 2. USB 2.0-only xHCI host bring-up

### 2.1 Address map

| Block | Base | Notes |
|---|---|---|
| Glue `usb` (`amlogic,meson-g12a-usb-ctrl`) | 0xFFE0_9000, size 0xA0 | U2P block of port *i* at +i*0x20 (R0 +0x0, R1 +0x4); USB_R0..R5 at +0x80..+0x94 |
| DWC3 / xHCI (`snps,dwc3`) | 0xFF50_0000, size 0x10_0000 | xHCI at +0x0000..+0x7FFF (capability registers at +0); DWC3 global block +0xC100..+0xC6FF; device block from +0xC700 |
| USB2 PHY0 | 0xFF63_6000, size 0x2000 | reset id 48 (`RESET_USB_PHY20`), clock = 24 MHz crystal |
| USB2 PHY1 (hub port) | 0xFF63_A000, size 0x2000 | reset id 49 (`RESET_USB_PHY21`) |
| USB3/PCIe combo PHY | 0xFF64_6000 | not used for USB 2.0-only |
| Reset controller (`amlogic,meson-axg-reset`) | 0xFFD0_1004, size 0x9C | pulse regs at base + (id/32)*4; level regs at base + 0x7C + (id/32)*4 |
| HHI (clocks, memory power) | 0xFF63_C000 | HHI_GCLK_MPEG1 +0x144, HHI_MEM_PD_REG0 +0x100 |
| AO RTI (power domains) | 0xFF80_0000 | AO_RTI_GEN_PWR_SLEEP0 +0xE8, AO_RTI_GEN_PWR_ISO0 +0xEC |
| Periphs GPIO (`gpio` bank node) | 0xFF63_4440 (gpio), 0xFF63_44E8 (pull), 0xFF63_4520 (pull-enable), 0xFF63_46C0 (mux), 0xFF63_4740 (drive strength) | section 3 |

Reset IDs used: `RESET_USB` = 34, `RESET_USB_PHY20` = 48, `RESET_USB_PHY21` = 49,
`RESET_PCIE_PHY` = 14 (USB3 only). Register/bit for each:

| ID | Pulse register (write-only "write 1 = one reset pulse") | Level register (active low: 0 = held in reset) |
|---|---|---|
| 34 | 0xFFD0_1008, bit 2 | 0xFFD0_1084, bit 2 |
| 48 | 0xFFD0_1008, bit 16 | 0xFFD0_1084, bit 16 |
| 49 | 0xFFD0_1008, bit 17 | 0xFFD0_1084, bit 17 |

Linux (`reset-meson-common.c`, `meson8b_param` used by `amlogic,meson-axg-reset`): `reset` =
write `BIT(id % 32)` to the pulse register (a plain write, other bits 0); `assert`/`deassert` =
RMW the level register bit to 0/1 (`level_low_reset = true`). U-Boot uses the level registers
(assert, 1 us, deassert) for the same lines. A driver should therefore make sure the level bit is
**1 (deasserted)** before relying on pulses. Whether the pulse register is self-clearing and how
long the pulse lasts is **(unverified)**; Linux writes it and continues without delay.

### 2.2 Who does what, in Linux order

The order below is what happens on an M5/M2 Pro with mainline Linux (glue `dr_mode = "otg"`, dwc3
`dr_mode = "host"`, phys = usb2-phy0, usb2-phy1, usb3-phy0). Steps marked [SS] are skipped when
the USB3 PHY is not listed.

1. Early, at controller/driver probe (not in the USB drivers):
   - GPIO controller probe: `usb-hub-hog` requests GPIOH_4, muxes it to GPIO and drives it
     **high** (gpiolib hog: output value, then direction = output).
   - `regulator-fixed` `vl_pwr_en` probe: requests GPIOH_6 as output **low** (`GPIOD_OUT_LOW`,
     because neither `regulator-boot-on` nor `regulator-always-on` is set). The hub has no power
     from here until step 3.
   - USB2 PHY probe (`phy_meson_g12a_usb2_probe`): `reset_control_deassert` = level bit 16/17 of
     0xFFD0_1084 set to 1.
   - Power domain attach of the glue (genpd): `meson_ee_pwrc_on` for `PWRC_SM1_USB_ID` if the
     domain reads as off (AO_RTI_GEN_PWR_SLEEP0 bit 17 = 1).
2. `dwc3_meson_g12a_probe` (glue): clock `CLKID_USB` on, pulse `RESET_USB`, collect PHYs,
   `usb_init` = `dwc3_meson_g12a_usb_init_glue` (U2P per port, USB_R1 FLADJ, USB_R5, [SS]
   `dwc3_meson_g12a_usb3_init`, `dwc3_meson_g12a_usb_otg_apply_mode`).
3. Still in the glue probe: `phy_init` on each PHY in phy-names order (PHY0, PHY1, [SS] USB3),
   then `phy_power_on` on each. `phy_power_on` first enables the PHY's `phy-supply`: PHY0 =
   `dc_in` (always on, no effect), **PHY1 = `vl_pwr_en` -> GPIOH_6 high = hub power on**. The G12A
   USB2 PHY has no `power_on` op; all PHY register work is in `phy_meson_g12a_usb2_init`.
4. `of_platform_populate`: the children `dwc2` (device-only, PHY1) and `dwc3` probe.
5. `dwc3_meson_g12a_otg_init`: because the glue's `dr_mode` is `otg`, it clears USB_R5 bit 7,
   requests the glue's ID interrupt and switches the OTG port (PHY1) to device mode if USB_R5
   bit 0 or bit 1 reads 1. A host-only driver skips all of this (section 6).
6. `dwc3_core_probe` -> `dwc3_core_init` -> `dwc3_core_init_mode` -> `dwc3_host_init` ->
   `xhci-plat` probe -> standard xHCI reset and run (section 4).

### 2.3 Numbered sequence for a host-only, USB 2.0-only driver

Each step: register (physical address), operation, delay, Linux source.

1. **Power domain USB on** (`meson_ee_pwrc_on`, `meson-ee-pwrc.c`, SM1 domain "USB" =
   `SM1_EE_PD(17)` + memory `{HHI_MEM_PD_REG0, GENMASK(31,30)}`, no domain reset, no domain clock).
   Skip if 0xFF80_00E8 bit 17 already reads 0 (Linux's `pwrc_ee_is_powered_off` reads only this
   bit).
   1. 0xFF80_00E8 (AO_RTI_GEN_PWR_SLEEP0): RMW clear bit 17. Wait 20 us.
   2. 0xFF63_C100 (HHI_MEM_PD_REG0): RMW clear bits 31:30. Wait 20 us.
   3. 0xFF80_00EC (AO_RTI_GEN_PWR_ISO0): RMW clear bit 17. No delay in Linux.
2. **Clock gate** (`clk_bulk_prepare_enable` in `dwc3_meson_g12a_probe`; `g12a_usb_general` in
   `g12a.c`): 0xFF63_C144 (HHI_GCLK_MPEG1) RMW set bit 26 (1 = clock on). This is the glue's only
   clock. The PHYs use the always-running 24 MHz crystal. `CLKID_USB1_DDR_BRIDGE` (HHI_GCLK_MPEG2
   bit 8) belongs to the `dwc2` device controller only. Both gates are `CLK_IGNORE_UNUSED` in Linux
   (never switched off at boot by Linux).
3. **Reset lines released**: 0xFFD0_1084 RMW set bits 2, 16 and 17 (level deasserted). Linux only
   deasserts 16/17 explicitly (PHY probe); bit 2 is never deasserted by Linux; U-Boot deasserts
   it **(the "set bit 2" is a safety step, inference)**.
4. **Pulse `RESET_USB`** (`reset_control_reset` in `dwc3_meson_g12a_probe`): write 0x0000_0004 to
   0xFFD0_1008. Linux waits nothing before the next step. Which blocks this resets (glue registers,
   DWC3 core) is **(unverified)**.
5. **U2P port 0** (`dwc3_meson_g12a_usb2_init_phy`, i = 0; U2P_R0 at 0xFFE0_9000):
   1. RMW set bit 3 (POWER_ON_RESET).
   2. RMW set bit 0 (HOST_DEVICE = 1 = host) (`dwc3_meson_g12a_set_phy_mode`, host).
   3. RMW clear bit 3.
   No delays in Linux.
6. **U2P port 1, the OTG port** (i = 1 = `USB2_OTG_PHY`; U2P_R0 at 0xFFE0_9020):
   1. RMW set bit 3 (POWER_ON_RESET).
   2. RMW set bits 4 (ID_PULLUP) and 5 (DRV_VBUS).
   3. RMW set bit 0 (HOST_DEVICE = host). Linux uses the OTG mode here, which is host at probe.
   4. RMW clear bit 3.
   U2P_R0 other bits: bit 1 POWER_OK, bit 2 HAST_MODE (not touched by Linux). U2P_R1 (+0x4) is
   status: bit 0 PHY_READY, bit 1 ID_DIG, bit 2 OTG_SESSION_VALID, bit 3 VBUS_VALID; Linux never
   reads it (useful as a diagnostic, meaning of PHY_READY timing **unverified**).
7. **Glue USB_R1** 0xFFE0_9084 (`dwc3_meson_g12a_usb_init_glue`): RMW bits 24:19
   (U3H_FLADJ_30MHZ) = 0x20.
8. **Glue USB_R5** 0xFFE0_9094: RMW set bit 4 (ID_DIG_EN_0), RMW set bit 5 (ID_DIG_EN_1), RMW
   bits 15:8 (ID_DIG_TH) = 0xFF.
9. [SS only, **skip**] `dwc3_meson_g12a_usb3_init`: USB_R3 0xFFE0_908C, USB_R2 0xFFE0_9088,
   USB_R1 bit 17 PORT_POWER_CONTROL_PRESENT and bits 31:25 TX_SWING_FULL = 127. (Note: Linux's
   mask for USB_R3 contains SSC_RANGE and REF_SSP_EN but not SSC_ENABLE, so the bit-0 value is
   discarded by the read-modify-write and SSC_ENABLE is not actually set.)
10. **Host role on the OTG port** (`dwc3_meson_g12a_usb_otg_apply_mode`, host branch; the
    `otg_phy_host_port_disable` branch is GXL/GXM only):
    1. USB_R0 0xFFE0_9080: RMW clear bit 31 (U2D_ACT: 1 routes PHY1 to the dwc2 device
       controller).
    2. USB_R4 0xFFE0_9090: RMW clear bit 1 (P21_SLEEP_M0).
    Linux does not touch USB_R0 bits 30:29 (U2D_SS_SCALEDOWN_MODE) in host mode; USB_R4 bits 3:2
    (MEM_PD), bit 4 (P21_ONLY), bit 0 (P21_PORT_RESET_0) are never written.
11. **USB2 PHY init, PHY0 then PHY1** (`phy_meson_g12a_usb2_init`, G12A variant; SM1 uses the
    G12A compatible). For PHY *p* with base B (0xFF63_6000 or 0xFF63_A000) and reset id R (48 or
    49):
    1. Crystal clock: always on, nothing to do.
    2. Pulse reset R: write BIT(R - 32) to 0xFFD0_1008 (0x0001_0000 for PHY0, 0x0002_0000 for
       PHY1). **Wait 1000 us** (`RESET_COMPLETE_TIME`).
    3. B + 0x54 (R21): RMW clear bit 2 (USB2_OTG_ACA_EN).
    4. B + 0x40 (R16) = **0x3940_0414**: MPLL_M [8:0] = 20, MPLL_N [14:10] = 1, MPLL_LOAD bit 22,
       MPLL_LOCK_LONG [25:24] = 1, MPLL_FAST_LOCK bit 27, MPLL_EN bit 28, MPLL_RESET bit 29.
       (24 MHz x 20 / 1 = 480 MHz.)
    5. B + 0x44 (R17) = **0x927E_0000**: MPLL_FRAC_IN [13:0] = 0, MPLL_LAMBDA1 [19:17] = 7,
       MPLL_LAMBDA0 [22:20] = 7, MPLL_FILTER_PVT2 [27:24] = 2, MPLL_FILTER_PVT1 [31:28] = 9
       (MPLL_FIX_EN bit 16 = 0, MPLL_FILTER_MODE bit 23 = 0).
    6. B + 0x48 (R18) = **0xAC5F_49E5**: MPLL_LKW_SEL [1:0] = 1, MPLL_LK_W [5:2] = 9,
       MPLL_LK_S [11:6] = 0x27, MPLL_DCO_M_EN bit 12 = 0, MPLL_DCO_CLK_SEL bit 13 = 0 (set only on
       A1), MPLL_PFD_GAIN [15:14] = 1, MPLL_ROU [18:16] = 7, MPLL_DATA_SEL [21:19] = 3,
       MPLL_BIAS_ADJ [23:22] = 1, MPLL_BB_MODE [25:24] = 0, MPLL_ALPHA [28:26] = 3,
       MPLL_ADJ_LDO [30:29] = 1, MPLL_ACG_RANGE bit 31 = 1.
    7. **Wait 100 us** (`PLL_RESET_COMPLETE_TIME`).
    8. B + 0x40 (R16) = **0x1940_0414** (same as 4 without MPLL_RESET). No delay after it.
    9. **No lock wait.** Neither Linux nor U-Boot polls for lock. R16 has MPLL_LOCK at bit 30 and
       MPLL_LOCK_DIG at bit 31; reading them as a diagnostic is possible but their behaviour is
       **(unverified)**.
    10. B + 0x50 (R20) = **0x0000_FE18**: USB2_IDDET_EN bit 0 = 0, USB2_OTG_VBUS_TRIM_2_0 [3:1] =
        4, USB2_OTG_VBUSDET_EN bit 4 = 1, USB2_AMON_EN bit 5 = 0, USB2_CAL_CODE_R5 bit 6 = 0,
        BYPASS_OTG_DET bit 7 = 0, USB2_DMON_EN bit 8 = 0, USB2_DMON_SEL_3_0 [12:9] = 15,
        USB2_EDGE_DRV_EN bit 13 = 1, USB2_EDGE_DRV_TRIM_1_0 [15:14] = 3, USB2_BGR_ADJ_4_0
        [20:16] = 0, USB2_BGR_START bit 21 = 0, USB2_BGR_VREF_4_0 [28:24] = 0, USB2_BGR_DBG_1_0
        [30:29] = 0, BYPASS_CAL_DONE_R5 bit 31 = 0.
    11. B + 0x10 (R4) = **0x080F_0F0F**: CALIB_CODE [7:0] = 0x0F, [15:8] = 0x0F, [23:16] = 0x0F,
        I_C2L_CAL_EN bit 24 = 0, I_C2L_CAL_RESET_N bit 25 = 0, TEST_BYPASS_MODE_EN bit 27 = 1,
        I_C2L_BIAS_TRIM [29:28] = 0 and [31:30] = 0. (G12A only; A1 writes R21 instead.)
    12. B + 0x0C (R3) = **0x0000_0034**: SQUELCH_REF [1:0] = 0, HSDIC_REF [3:2] = 1,
        DISC_THRESH [7:4] = 3.
    13. B + 0x38 (R14) = **0x0000_0000** (I_RDP_EN, I_RPU_SW1/2_EN, PG_RSTN, bypass controls all
        0).
    14. B + 0x34 (R13) = **0x0007_8000**: UPDATE_PMA_SIGNALS bit 15 = 1, MIN_COUNT_FOR_SYNC_DET
        [20:16] = 7, everything else 0.
    All writes except step 3 are full 32-bit writes. Linux and U-Boot produce identical values
    (U-Boot additionally uses assert/1 us/deassert on the level register instead of a pulse).
12. **Hub power and reset** (section 3): GPIOH_4 output high (should already be, Linux sets it at
    boot), GPIOH_6 output high. Linux turns GPIOH_6 on exactly here (`phy_power_on` of PHY1
    enables `phy-supply`), with no settle delay (`vl_pwr_en` has no `startup-delay-us`). The hub
    is then detected by the normal USB connect debounce on the xHCI root port. Its own power-up
    time is **(unverified)**; a driver that turns the hub on before starting the xHCI is
    equivalent to Linux, where the xHCI comes up after this point. For reference, Linux's generic
    onboard-hub driver (`drivers/usb/misc/onboard_usb_dev.h`, not used by these board trees)
    gives the VL817 a reset pulse of 10 us (`reset_us = 10`) and one supply; the vendor tree
    holds both GPIOs low for 100 ms before releasing them. To re-reset the hub: GPIOH_4 low for
    at least 10 us (100 ms is what the vendor uses), then high.
13. **DWC3 global setup** (section 4.2), then **xHCI** reset and run (section 4.3).

Do **not** request or enable the glue interrupt (SPI 16) and do not follow USB_R5 ID bits:
section 6.

### 2.4 Leaving out the USB3 PHY

- In Linux the glue counts PHYs by name: without "usb3-phy0" in `phys`, `usb3_ports = 0`, the
  whole `dwc3_meson_g12a_usb3_init` is skipped (USB_R1 bit 17 and bits 31:25, USB_R2, USB_R3 stay
  at whatever value they had), and no USB3 PHY `init`/`power_on` runs. Nothing else in the glue
  changes. This configuration is shipped in mainline for an SM1 board: `meson-sm1-odroid-hc4.dts`
  sets `phys = <&usb2_phy0>, <&usb2_phy1>` with PCIe enabled on the combo PHY, and
  `meson-sm1-khadas-vim3l.dts` documents the same override for its PCIe mode.
- The xHCI controller is unchanged: its root-port set is fixed by the hardware configuration and
  read from the xHCI Supported Protocol extended capabilities (Linux `dwc3_get_num_ports` does
  exactly this). Expect a USB 2.0 protocol capability with the two HS ports and a USB 3.0 protocol
  capability with SuperSpeed port(s) that simply never connect **(inference; the actual counts on
  SM1 are unverified, read them at run time)**. On the HC4 precedent the combo PHY is running in
  PCIe mode; with neither PCIe nor USB3 powered (RustPi's case) the SuperSpeed port has no PHY
  clock at all, and whether that affects xHCI reset or port state is **(unverified)**. If HCRST or
  CNR (section 4.3) never complete, the glue has USB_R1 bit 16 `U3H_HOST_U3_PORT_DISABLE` (never
  used by Linux; effect **unverified**).
- Behind the hub: with only USB 2.0, the VL817 enumerates as its USB 2.0 hub half (VIA vendor ID
  0x2109, product 0x2817; 0x0817 is the USB 3.x half; IDs from Linux `onboard_usb_dev.c`), and
  USB 3.0 devices fall back to high speed.
- If U-Boot ran `usb start` with the M5 tree, it did the SuperSpeed glue setup (U-Boot's glue has
  the same `usb3_init`), so USB_R1 bit 17 (PORT_POWER_CONTROL_PRESENT) may be 1 at kernel entry.
  Whether `RESET_USB` clears the glue registers is **(unverified)**; handle xHCI port power
  generically (section 4.3).

## 3. GPIO: driving GPIOH_4 and GPIOH_6

### 3.1 Numbers

From `include/dt-bindings/gpio/meson-g12a-gpio.h` (periphs controller numbering, bank Z starts at
0): `GPIOH_0` = 16 ... **`GPIOH_4` = 20**, `GPIOH_5` = 21, **`GPIOH_6` = 22**, `GPIOH_7` = 23,
`GPIOH_8` = 24. `GPIO_ACTIVE_HIGH` = 0, `GPIO_ACTIVE_LOW` = 1 (`dt-bindings/gpio/gpio.h`).

Device tree (`#gpio-cells = <2>` on `gpio: bank@40`, `gpio-ranges = <&periphs_pinctrl 0 0 86>`):

- Reset: `usb-hub-hog` child of `&gpio`: `gpio-hog; gpios = <GPIOH_4 GPIO_ACTIVE_HIGH>` = cells
  `<20 0>` (no phandle: a hog names a line of its parent), `output-high`, `line-name =
  "usb-hub-reset"`. Signal name on the board: VL-RST_N (active-low reset, so high = running).
- Power: `vl_pwr_en: regulator-vl-pwr-en`, `compatible = "regulator-fixed"`, 5 V, `vin-supply =
  <&dc_in>`, `gpio = <&gpio GPIOH_6 GPIO_ACTIVE_HIGH>` = `<&gpio 22 0>`, `enable-active-high`, not
  always-on, not boot-on. Consumer: `&usb2_phy1 { phy-supply = <&vl_pwr_en>; }`.

### 3.2 Register layout, bank H (`pinctrl-meson-g12a.c` tables, `pinctrl-meson.c`,
`pinctrl-meson-axg-pmx.c`)

Bank H descriptor (pull-enable reg 3 bit 0, pull reg 3 bit 0, dir reg 9 bit 0, out reg 10 bit 0,
in reg 11 bit 0, drive-strength reg 4 bit 0; mux bank reg 0xB offset 0). Register = region base
+ reg x 4; bit = (pin - GPIOH_0) x stride (stride 1, drive strength 2, mux 4).

| Function | Register (address) | GPIOH_4 | GPIOH_6 | Meaning |
|---|---|---|---|---|
| Mux | 0xFF63_46EC (mux region + 0xB x 4) | bits 19:16 | bits 27:24 | 4-bit function; **0 = GPIO** (Linux `meson_axg_pmx_request_gpio` writes 0) |
| Direction (output enable) | 0xFF63_4464 (gpio region + 9 x 4) | bit 4 | bit 6 | **0 = output, 1 = input** (Linux writes `!out`) |
| Output value | 0xFF63_4468 (gpio + 10 x 4) | bit 4 | bit 6 | 1 = high |
| Input value | 0xFF63_446C (gpio + 11 x 4) | bit 4 | bit 6 | read-only pin level |
| Pull enable | 0xFF63_452C (pull-enable region + 3 x 4) | bit 4 | bit 6 | 1 = pull enabled |
| Pull direction | 0xFF63_44F4 (pull region + 3 x 4) | bit 4 | bit 6 | 1 = pull-up, 0 = pull-down |
| Drive strength | 0xFF63_4750 (ds region + 4 x 4) | bits 9:8 | bits 13:12 | 2-bit code |

Linux order for an output (`meson_pinconf_set_output_drive`): write the output value first, then
clear the direction bit. Linux never touches pull or drive strength for these two lines (hog and
fixed regulator set no bias). Recommended driver sequence per pin: RMW mux nibble = 0, RMW output
bit = 1, RMW direction bit = 0. Reset defaults of mux, direction and pull for these pads are
**(unverified)**.

Other users of these pins in the pin tables (irrelevant when muxed to GPIO): GPIOH_4 =
spi1_mosi, uart_c_rts, spdif_out_h; GPIOH_6 = spi1_ss0, i2c1_sda_h6, uart_c_rx, iso7816_clk_h.

### 3.3 State left by U-Boot

- U-Boot mainline for these boards does not enable `CONFIG_GPIO_HOG` (not in either defconfig,
  not selected by `mach-meson`), so **the GPIOH_4 hog is not applied by U-Boot**: GPIOH_4 is at
  whatever its pad reset state is (and how the board pulls VL-RST_N is **unverified**).
- U-Boot enables a PHY's `phy-supply` in `generic_phy_power_on` (`phy-uclass.c`) and has
  `CONFIG_DM_REGULATOR_FIXED`, so **GPIOH_6 is driven high only if USB was started** in U-Boot
  (`usb start`, or distro boot reaching the USB target). Otherwise it is untouched.
- Conclusion: program mux, value and direction of both pins explicitly.

## 4. DWC3 core in host mode

### 4.1 Layout

Controller base 0xFF50_0000 (resource size 0x10_0000). xHCI registers 0x0000..0x7FFF: capability
registers at 0xFF50_0000 (CAPLENGTH byte 0, HCSPARAMS1 +0x4, ...), operational registers at base +
CAPLENGTH. Linux hands only 0x0..0x7FFF to `xhci-plat` and maps the DWC3 global block from
0xC100 (it subtracts 0xC100 internally; the addresses below are absolute).

| Register | Address | Relevant fields |
|---|---|---|
| GSBUSCFG0 | 0xFF50_C100 | bits 7:0 INCR burst enables, bits 31:16 REQINFO (bus attributes). Linux leaves it at reset value here (no `snps,incr-burst-type-adjustment`, no REQINFO property) |
| GCTL | 0xFF50_C110 | bit 0 DSBLCLKGTNG, bit 1 GBLHIBERNATIONEN, bit 2 U2EXIT_LFPS, bit 3 DISSCRAMBLE, bits 5:4 SCALEDOWN, bits 7:6 RAMCLKSEL, bit 10 SOFITPSYNC, bit 11 CORESOFTRESET, **bits 13:12 PRTCAPDIR (1 = host, 2 = device, 3 = OTG)**, bit 16 U2RSTECN, bits 31:19 PWRDNSCALE |
| GSTS | 0xFF50_C118 | bits 1:0 CURMOD (1 = host) |
| GUCTL1 | 0xFF50_C11C | bit 10 RESUME_OPMODE_HS_HOST, bit 16 PARKMODE_DISABLE_HS, **bit 17 PARKMODE_DISABLE_SS**, bit 24 DEV_L1_EXIT_BY_HW, bit 26 DEV_FORCE_20_CLK_FOR_30_CLK, bit 28 TX_IPGAP_LINECHECK_DIS, bit 31 DEV_DECOUPLE_L1L2_EVT |
| GSNPSID | 0xFF50_C120 | bits 31:16 = 0x5533 for DWC_usb3, bits 15:0 revision (e.g. 0x5533_300A = 3.00a) |
| GUID | 0xFF50_C128 | free-form; Linux writes its version code |
| GUCTL | 0xFF50_C12C | bits 31:22 REFCLKPER: not written here (no `ref` clock and no `snps,ref-clock-period-ns` in the DT) |
| GHWPARAMS0..7 | 0xFF50_C140..C15C | GHWPARAMS0 bits 1:0 mode (0 device, 1 host-only, 2 DRD), bits 31:24 address width; GHWPARAMS1 bits 25:24 EN_PWROPT; GHWPARAMS3 bits 3:2 HS PHY interface (1 = UTMI+) |
| GUCTL2 | 0xFF50_C19C | bit 14 RST_ACTBITLATER (device-side) |
| GUSB2PHYCFG(n) | 0xFF50_C200 + 4n | bit 3 PHYIF (UTMI width), bit 4 ULPI_UTMI_SEL, **bit 6 SUSPHY**, bit 8 ENBLSLPM, bit 9 XCVRDLY, bits 13:10 USBTRDTIM, bit 17 ULPIEXTVBUSDRV, bit 30 U2_FREECLK_EXISTS, bit 31 PHYSOFTRST |
| GUSB3PIPECTL(n) | 0xFF50_C2C0 + 4n | bit 17 SUSPHY, bit 27 UX_EXIT_PX, bit 31 PHYSOFTRST |
| GFLADJ | 0xFF50_C630 | **bits 5:0 GFLADJ_30MHZ**, bit 7 GFLADJ_30MHZ_SDBND_SEL, bits 21:8 REFCLK_FLADJ, bit 23 REFCLK_LPM_SEL, bits 30:24 240MHZDECR, bit 31 240MHZDECR_PLS1 |
| DCTL | 0xFF50_C704 | bit 30 CSFTRST (device-block soft reset), bit 31 RUN_STOP |

The DWC3 node has no `clocks`, `resets` or `phys`: the dwc3 core driver does no PHY or reset work
of its own on this SoC (all of it is the glue's, section 2).

### 4.2 What Linux programs (`dwc3_core_probe` -> `dwc3_core_init` -> `dwc3_core_init_mode`)

Version-dependent steps depend on GSNPSID; read it first (the SM1 revision is **unverified**).

1. Validate GSNPSID bits 31:16 = 0x5533 (`dwc3_core_is_valid`), cache GHWPARAMS0..8.
2. If GHWPARAMS0 bits 31:24 = 64: 64-bit DMA mask. If GHWPARAMS0 bits 1:0 = 1 (host-only), count
   ports from the xHCI Supported Protocol capabilities; otherwise assume 1 USB2 + 1 USB3 port and
   program only GUSB2PHYCFG(0)/GUSB3PIPECTL(0). (Whether SM1's DWC3 is host-only or DRD is
   **unverified**; with two USB2 PHYs feeding it, host-only is likely.)
3. `dwc3_phy_setup`, before any reset:
   - each GUSB3PIPECTL(n): RMW clear bit 27 (UX_EXIT_PX) and bit 17 (SUSPHY); no SS quirks are
     set in this DT.
   - each GUSB2PHYCFG(n): bits 3 and 13:10 (PHYIF/USBTRDTIM) **unchanged** (no `phy_type`
     property; reset defaults are used, value **unverified**); RMW **clear bit 6 (SUSPHY)**; RMW
     **set bit 8 (ENBLSLPM)**; bit 30 unchanged; bit 17 unchanged.
4. `dwc3_core_soft_reset`: on the first init (role not yet host) DCTL 0xFF50_C704: set bit 30,
   clear bit 31, then poll bit 30 until it reads 0 (1 us steps, at most 1000 tries; the 50 ms
   post-delay applies only to DWC_usb31 <= 1.80a). In host role Linux skips it entirely: "XHCI
   driver will reset the host block". This is a device-side reset; a host-only driver can rely on
   the xHCI HCRST instead **(inference from the Linux comment)**.
5. GUID 0xFF50_C128 = any value (Linux version code; cosmetic).
6. `dwc3_core_setup_global_control`, GCTL 0xFF50_C110 RMW:
   - clear bits 5:4 (SCALEDOWN; non-zero values are simulation-only scaling);
   - by GHWPARAMS1 bits 25:24: if 1 (clock gating): set bit 0 + bit 10 for revisions 2.10a..2.50a
     in host/OTG, else clear bit 0; if 2 (hibernation): set bit 1;
   - clear bit 3 (DISSCRAMBLE);
   - set bit 16 (U2RSTECN) only for revisions < 1.90a.
7. `dwc3_frame_length_adjustment` (`snps,quirk-frame-length-adjustment = <0x20>`): only for
   revision >= 2.50a. If GFLADJ bits 5:0 != 0x20: RMW bits 5:0 = 0x20 and set bit 7
   (SDBND_SEL). 0x20 is the xHCI default (125 us microframe at the 60 MHz-derived count); the glue
   USB_R1 FLADJ_30MHZ field gets the same 0x20 (step 2.3.7).
8. `dwc3_ref_clk_period`: no effect here (no reference clock described). `dwc3_set_incr_burst_type`
   and `dwc3_config_soc_bus`: no effect (no properties).
9. Event buffers (GEVNTADR/GEVNTSIZ/GEVNTCOUNT): Linux sets them up even for host; they carry
   device-controller events. Not needed for xHCI **(inference)**.
10. GUCTL2 0xFF50_C19C: set bit 14 for revisions >= 3.10a (device-side). Clear bit 19 only for
    3.20a.
11. GUCTL1 0xFF50_C11C RMW (only for revisions >= 2.50a): set bit 24 (>= 2.90a, device-side),
    set bit 31 (>= 3.00a, device-side), **set bit 17 (PARKMODE_DISABLE_SS)** because of
    `snps,parkmode-disable-ss-quirk`, bit 26 cleared (>= 2.90a, maximum speed not limited). Park
    mode is an xHCI scheduling optimisation; bit 17 only disables it for SuperSpeed traffic, so
    it has no effect on a USB 2.0-only host (bit 16 for HS is not set).
12. `dwc3_core_init_mode`, host (`dr_mode = "host"`): `dwc3_set_prtcap(HOST)`: GCTL RMW bits
    13:12 = 01. (For a DRD core, if the field changes, Linux first clears SUSPHY on all ports.)
13. `dwc3_host_init`: `dwc3_power_off_all_roothub_ports`: for every xHCI port (count from
    HCSPARAMS1 bits 31:24), PORTSC at operational base + 0x400 + 0x10 x (port - 1): clear bit 9
    (PP). Linux does a plain read-modify-write of PORTSC here; a careful driver masks the RW1C
    change bits and PED (bit 1, write-1-to-disable) when writing PORTSC. Then the xHCI platform
    device is created with the interrupt of the dwc3 node.
14. After the xHCI has been started (`dwc3_xhci_plat_start` -> `dwc3_enable_susphy(true)`): set
    GUSB3PIPECTL(n) bit 17 for every USB3 port; **GUSB2PHYCFG(n) bit 6 stays 0** because of
    `snps,dis_u2_susphy_quirk`. That is all `dis_u2_susphy_quirk` changes: the USB2 PHYs are never
    allowed to be suspended by the controller.

### 4.3 xHCI quirks Linux applies to DWC3 (`host.c` -> `xhci-plat.c`)

- `XHCI_SG_TRB_CACHE_SIZE_QUIRK` (always): for scatter-gather transfers, if within any window of
  the controller's TRB cache (8 TRBs at high speed, 16 at SuperSpeed) the data adds up to less than
  one max packet, Linux copies the transfer into one contiguous bounce buffer instead. A driver
  that only queues single-buffer transfers (one or few TRBs per TD) is not affected.
- `XHCI_WRITE_64_HI_LO` (always): the 64-bit ERSTBA (Event Ring Segment Table Base Address) is
  written high dword first, then low dword. Other 64-bit registers use the normal low-then-high
  order.
- `XHCI_BROKEN_PORT_PED` (revisions <= 3.00a only): never disable a root port by writing 1 to
  PORTSC.PED; port disable requests are ignored.
- `num-hc-interrupters` = 1 (default): one interrupter.
- `usb3-lpm-capable` / `usb2-lpm-disable`: not set in this DT (no change).
- Generic xHCI steps a driver must do anyway: wait USBSTS.CNR (bit 11) = 0, halt, HCRST (USBCMD
  bit 1) and wait for it to clear, allocate DCBAA, scratchpad buffers (HCSPARAMS2), command ring
  and event ring, run. If HCCPARAMS1.PPC (bit 3) = 1, set PORTSC.PP on each root port (Linux
  cleared it in step 13); if PPC = 0 ports are always powered. PPC may follow glue USB_R1 bit 17
  **(unverified)**.

## 5. DMA and caches

- No `dma-coherent` on any USB node, and no `dma-ranges` anywhere in `meson-g12-common.dtsi` or
  `meson-sm1.dtsi` (the `soc` and `apb` buses have plain `ranges`). Linux therefore treats the
  DWC3/xHCI as **non-coherent**: coherent allocations (rings, contexts, DCBAA, ERST, scratchpad)
  are mapped non-cacheable and streaming buffers get explicit cache maintenance.
- A RustPi driver must either put all xHCI data structures and transfer buffers in memory mapped
  Normal Non-Cacheable, or clean (DC CVAC) before the controller reads and invalidate (DC IVAC)
  after the controller writes, with a DSB before ringing a doorbell. Clean/invalidate on cache-line
  (64 bytes) boundaries; transfer buffers must not share cache lines with CPU-written data.
- DMA addresses = physical addresses (no translation). RAM ends below 0xF500_0000, so every buffer
  is below 4 GiB and the 32/64-bit addressing question (GHWPARAMS0 bits 31:24, xHCI
  HCCPARAMS1.AC64) does not arise; write the upper address dwords as 0.
- GSBUSCFG0 bits 31:16 (bus request attributes) are left at reset value by Linux **(their reset
  value is unverified)**.

## 6. Interrupts

| Source | DT | GIC |
|---|---|---|
| xHCI (dwc3 node) | `GIC_SPI 30 IRQ_TYPE_LEVEL_HIGH` | **INTID 62, level, active high** |
| Glue (ID pin change) | `GIC_SPI 16 IRQ_TYPE_LEVEL_HIGH` | INTID 48 |
| dwc2 device controller | `GIC_SPI 31 IRQ_TYPE_LEVEL_HIGH` | INTID 63 |

- The xHCI uses only interrupter 0 on SPI 30 (dwc3's `host.c` takes the dwc3 node's interrupt
  "host", "dwc_usb3" or index 0; the node has a single unnamed one). Polling the event ring
  without interrupts also works.
- The glue interrupt matters only in OTG mode: Linux requests it because the glue's `dr_mode` is
  `"otg"`, and on an ID change (USB_R5 bit 0 ID_DIG_SYNC or bit 1 ID_DIG_REG = 1 means device) it
  switches PHY1 (the hub port) to device mode (U2P_R0 bit 0 = 0, USB_R0 bit 31 = 1, USB_R4
  bit 1 = 1). A host-only driver must **not** follow the ID pin, leaves SPI 16 disabled, and can
  clear USB_R5 bit 7 (ID_DIG_IRQ) once. Why the ID pin reads "host" on the M5 under Linux (board
  wiring of PHY1's ID) is **(unverified)**.

## 7. State at kernel entry

- If U-Boot never started USB: glue, PHYs, power domain and xHCI are in an unknown (probably
  reset) state; GPIOH_6 not driven; GPIOH_4 not driven.
- If U-Boot started USB (the M5 tree includes the USB3 PHY): power domain on, glue programmed
  including the SuperSpeed part, both USB2 PHYs and the combo PHY in USB3 mode, PCIe PLL running,
  GPIOH_6 high, xHCI possibly still running with DMA into U-Boot memory (`bpi-m5-port.md` section
  5: not removed by `bootm`). U-Boot's glue forces PHY1 to device mode while the `dwc2` gadget is
  bound (`dwc3_meson_g12a_child_pre_probe`) and back to host afterwards.
- Therefore: always run the full sequence, including the xHCI HCRST before any memory the
  controller might still be using is reused.

## 8. USB bring-up checklist

| # | Step | Register / action | Check |
|---|---|---|---|
| 1 | USB power domain on | 0xFF80_00E8 clr b17; 20 us; 0xFF63_C100 clr b31:30; 20 us; 0xFF80_00EC clr b17 | [ ] |
| 2 | Glue clock on | 0xFF63_C144 set b26 | [ ] |
| 3 | Reset levels deasserted | 0xFFD0_1084 set b2, b16, b17 | [ ] |
| 4 | Pulse RESET_USB | write 0x4 to 0xFFD0_1008 | [ ] |
| 5 | U2P port 0 host | 0xFFE0_9000: set b3; set b0; clr b3 | [ ] |
| 6 | U2P port 1 host | 0xFFE0_9020: set b3; set b4+b5; set b0; clr b3 | [ ] |
| 7 | FLADJ in glue | 0xFFE0_9084 b24:19 = 0x20 | [ ] |
| 8 | ID filter | 0xFFE0_9094 set b4, b5; b15:8 = 0xFF | [ ] |
| 9 | Host routing | 0xFFE0_9080 clr b31; 0xFFE0_9090 clr b1 | [ ] |
| 10 | PHY0 init | pulse 0x1_0000 at 0xFFD0_1008; 1 ms; R21 clr b2; R16 0x39400414; R17 0x927E0000; R18 0xAC5F49E5; 100 us; R16 0x19400414; R20 0xFE18; R4 0x080F0F0F; R3 0x34; R14 0; R13 0x78000 (base 0xFF63_6000) | [ ] |
| 11 | PHY1 init | same with pulse 0x2_0000, base 0xFF63_A000 | [ ] |
| 12 | Hub reset released | GPIOH_4: 0xFF63_46EC b19:16 = 0; 0xFF63_4468 set b4; 0xFF63_4464 clr b4 | [ ] |
| 13 | Hub power on | GPIOH_6: 0xFF63_46EC b27:24 = 0; 0xFF63_4468 set b6; 0xFF63_4464 clr b6 | [ ] |
| 14 | DWC3 identity | GSNPSID 0xFF50_C120 hi = 0x5533; read GHWPARAMS0/1/3 | [ ] |
| 15 | DWC3 PHY config | GUSB2PHYCFG(n) clr b6, set b8; GUSB3PIPECTL(n) clr b27, b17 | [ ] |
| 16 | GCTL | clr b5:4, b3; power-opt rule; b13:12 = 01 (host) | [ ] |
| 17 | GFLADJ | if rev >= 2.50a and b5:0 != 0x20: b5:0 = 0x20, set b7 | [ ] |
| 18 | GUCTL1 | set b17 (rev >= 2.50a) | [ ] |
| 19 | xHCI | CNR clear, HCRST, structures in non-cacheable memory, run; PP if PPC | [ ] |
| 20 | Keep SUSPHY off | GUSB2PHYCFG(n) b6 stays 0 after start | [ ] |
| 21 | Ports | find the HS root port with CCS = 1 (the hub on PHY1), reset, address, enumerate hub | [ ] |

## 9. Most likely causes of "controller answers but no device ever appears"

From what the Linux code takes care of on this SoC:

1. **PHY1 still routed to the device controller.** U2P_R0 bit 0 of port 1 (0xFFE0_9020) left 0,
   or USB_R0 bit 31 (U2D_ACT) / USB_R4 bit 1 left 1, e.g. from U-Boot's gadget handling or from
   following the ID pin. The xHCI runs but its HS port behind PHY1, where the hub is, never sees a
   connect. Linux forces host in `dwc3_meson_g12a_usb2_init_phy` and
   `dwc3_meson_g12a_usb_otg_apply_mode`.
2. **Hub unpowered or held in reset.** GPIOH_6 not high (Linux only drives it in PHY1's
   `phy_power_on`, and it was driven low at regulator probe), GPIOH_4 not high (U-Boot does not
   apply the hog), or the pad not muxed to GPIO / direction bit not cleared (0 = output).
3. **USB2 PHY not (re)initialised.** PHY reset level left asserted (0xFFD0_1084 bits 16/17 = 0),
   PLL registers not written in the order R16 (with RESET) -> R17 -> R18 -> 100 us -> R16
   (without RESET), the 1 ms wait after the reset pulse skipped, or the tuning writes (R20, R4,
   R3, R14, R13) missing. The disconnect threshold (R3) and the PMA update (R13) are what make
   high-speed connect/disconnect detection work **(inference from the field names)**.
4. **USB2 PHY suspended or non-coherent memory.** GUSB2PHYCFG bit 6 (SUSPHY) set, which Linux
   prevents on this SoC with `snps,dis_u2_susphy_quirk`; or rings/event ring in cacheable memory
   without maintenance (no `dma-coherent`), so Port Status Change events are written by the
   controller but never seen by the CPU. Also check root-port power: if HCCPARAMS1.PPC = 1, PORTSC.PP
   must be set (Linux's dwc3 host init clears it first).

## Sources

Linux mainline (raw.githubusercontent.com/torvalds/linux/master/...):

- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m2-pro.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m5.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12-common.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-odroid-hc4.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-khadas-vim3l.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-khadas-vim3.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/dwc3/dwc3-meson-g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/dwc3/core.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/dwc3/core.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/dwc3/host.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/phy/amlogic/phy-meson-g12a-usb2.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/phy/amlogic/phy-meson-g12a-usb3-pcie.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/phy/phy-core.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pmdomain/amlogic/meson-ee-pwrc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/reset/amlogic/reset-meson.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/reset/amlogic/reset-meson-common.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson-g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson-axg-pmx.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/clk/meson/g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/regulator/fixed.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/misc/onboard_usb_dev.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/misc/onboard_usb_dev.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/host/xhci-plat.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/host/xhci.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/host/xhci.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/host/xhci-hub.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/usb/host/xhci-mem.c
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/gpio/meson-g12a-gpio.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/gpio/gpio.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/reset/amlogic,meson-g12a-reset.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/power/meson-sm1-power.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/clock/g12a-clkc.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/phy/phy.h

U-Boot mainline (raw.githubusercontent.com/u-boot/u-boot/master/...):

- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/usb/dwc3/dwc3-meson-g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/phy/meson-g12a-usb2.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/phy/phy-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/gpio/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/configs/bananapi-m2-pro_defconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/configs/bananapi-m5_defconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/index.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/bananapi-m2pro.rst
- https://raw.githubusercontent.com/u-boot/u-boot/master/doc/board/amlogic/bananapi-m5.rst
- https://api.github.com/repos/u-boot/u-boot/contents/doc/board/amlogic (directory listing)

Banana Pi:

- https://docs.banana-pi.org/en/BPI-M2_Pro/BananaPi_BPI-M2_Pro
- https://docs.banana-pi.org/en/BPI-M5_M2_Pro/GettingStarted_BPI-M5_M2_Pro
- https://docs.banana-pi.org/en/BPI-M5/BananaPi_BPI-M5
- https://raw.githubusercontent.com/Dangku/Amlogic-linux/885070c451194d3d6b41fe14de2151f7add919e4/arch/arm64/boot/dts/amlogic/meson64_bananapi_m2_pro.dts
- https://raw.githubusercontent.com/Dangku/Amlogic-linux/885070c451194d3d6b41fe14de2151f7add919e4/arch/arm64/boot/dts/amlogic/meson64_bananapi_m5.dts
- https://raw.githubusercontent.com/Dangku/Amlogic-linux/885070c451194d3d6b41fe14de2151f7add919e4/arch/arm64/boot/dts/amlogic/mesong12_bananapi_common.dtsi
- https://api.github.com/repos/BPI-SINOVOIP/BPI-M5-bsp/contents/ (submodule pointer to the vendor kernel commit above)

Armbian:

- https://raw.githubusercontent.com/armbian/build/main/config/boards/bananapim2pro.csc
- https://www.armbian.com/bananapim2pro/

## Not verified

- M2 Pro hub chip (VL817 or other), its downstream port assignment (two Type-A ports, the
  RTL8821CU), and VL817 power-up/reset timing. Schematic not read.
- Which pin powers the M2 Pro's RTL8821CU: the vendor tree says GPIOAO_3 active high, mainline
  uses GPIOAO_3 as button SW1.
- Which SoC PHY the M2 Pro micro-USB OTG port and the M5 USB-C port use, and how they coexist
  with the hub on PHY1; why the glue's ID input reads "host" on these boards.
- RAM size reported by the M5 boot firmware on a 2 GB M2 Pro (expect 0x8000_0000 in `/memory`).
- Pad reset states (mux, direction, pull) of GPIOH_4 and GPIOH_6, and the board pull on VL-RST_N.
- Whether the reset pulse register self-clears, the pulse width, and which blocks `RESET_USB`
  (id 34) resets (glue registers, DWC3 core).
- Meaning/timing of U2P_R1.PHY_READY and of the PHY PLL lock bits R16 bits 30/31 (no source polls
  them).
- SM1 DWC3 revision (GSNPSID), GHWPARAMS0 mode (host-only or DRD), GHWPARAMS1 power option,
  reset values of GUSB2PHYCFG PHYIF/USBTRDTIM and GSBUSCFG0.
- xHCI root-port counts on SM1, and the behaviour of the SuperSpeed root port (and of HCRST) when
  neither the USB3 PHY nor the PCIe PLL is running; effect of glue USB_R1 bit 16
  (U3H_HOST_U3_PORT_DISABLE) and whether HCCPARAMS1.PPC follows USB_R1 bit 17.
- Whether the analogue audio / CVBS blocks enabled by the M5 tree have any effect on an M2 Pro
  (believed harmless).
