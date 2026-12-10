# Ethernet and SD/eMMC on Amlogic SM1 (BPI-M5 / BPI-M2 Pro): driver facts

Companion to `bpi-m5-port.md` (sections 4 "Storage", 6 "Ethernet", 11 "Other controllers") and
`bpi-m5-usb.md` (GPIO register layout, power domains, reset controller). Target: a polled
gigabit Ethernet driver (DesignWare GMAC 3.70a + Realtek RTL8211F over RGMII) and a polled
SD/eMMC block driver (Amlogic `meson-gx-mmc` v3 controller) for an S905X3 board. The user's board
is a **BPI-M2 Pro** booted by U-Boot built for the **BPI-M5**, so the kernel receives the M5
device tree as U-Boot sees it (U-Boot's own tree with the `-u-boot.dtsi` additions). Both board
files share `meson-sm1-bananapi.dtsi`, which holds every Ethernet, SD and eMMC node; nothing in
this document differs between the two boards.

Compiled 2026-12-10 from Linux mainline (master) and U-Boot mainline (master). The board runs
Armbian's U-Boot 2024.07; differences between that release and master were not checked. Facts are
restated as numbers and identifiers; no third-party code is reproduced. **(unverified)** marks
anything not confirmed in a primary source; **(inference)** marks a conclusion drawn from the code
rather than stated by it; **(computed)** marks a register value assembled here from field
definitions in the sources. All are collected in "Not verified" at the end.

Conventions: "RMW set/clear" = read-modify-write of only the named bits. Bit numbers are 0-based.
GIC INTID = SPI + 32. All registers are 32 bits wide, little-endian, accessed with 32-bit loads
and stores. "Linux" = mainline Linux, "U-Boot" = mainline U-Boot.

## 0. Address map used in this document

| Block | Base | Notes |
|---|---|---|
| HHI (clock gates, memory power) | 0xFF63_C000 | HHI_MEM_PD_REG0 +0x100, HHI_GCLK_MPEG0 +0x140, HHI_GCLK_MPEG1 +0x144, HHI_NAND_CLK_CNTL +0x25C, HHI_SD_EMMC_CLK_CNTL +0x264, HHI_FIX_PLL_CNTL1 +0x2A4 |
| Reset controller | 0xFFD0_1004 | Pulse: write BIT(id % 32) to 0xFFD0_1004 + (id / 32) * 4. Level (active low, 1 = released): 0xFFD0_1080 + (id / 32) * 4 |
| Periphs GPIO | gpio 0xFF63_4440, pull 0xFF63_44E8, pull-enable 0xFF63_4520, mux 0xFF63_46C0, drive 0xFF63_4740 | see A.3, B.6, `bpi-m5-usb.md` section 3.2 |
| AO GPIO | mux 0xFF80_0014, drive 0xFF80_001C, gpio 0xFF80_0024 | pull and pull-enable live in the gpio region (`meson_g12a_aobus_parse_dt_extra`) |
| PRG_ETH glue | 0xFF63_4540 (PRG_ETH0), 0xFF63_4544 (PRG_ETH1) | second `reg` of the `ethmac` node |
| GMAC (MAC + DMA) | 0xFF3F_0000, size 0x1_0000 | MAC registers at +0x0000, DMA at +0x1000 |
| MDIO multiplexer | 0xFF64_C000, size 0xA4 | `eth_phy: mdio-multiplexer@4c000` under `apb: bus@ff600000` |
| SD controller (`sd_emmc_b`) | 0xFFE0_5000, size 0x800 | SPI 190 = INTID 222, level high |
| eMMC controller (`sd_emmc_c`) | 0xFFE0_7000, size 0x800 | SPI 191 = INTID 223, level high |

Reset ids (`amlogic,meson-g12a-reset.h`): RESET_ETHERNET 43 (pulse 0xFFD0_1008 bit 11, level
0xFFD0_1084 bit 11), RESET_SD_EMMC_B 45 (bit 13), RESET_SD_EMMC_C 46 (bit 14).

# Part A: Ethernet

## A.1 Device tree recap (Linux `meson-g12-common.dtsi`, `meson-sm1.dtsi`, `meson-sm1-bananapi.dtsi`; U-Boot `meson-sm1-bananapi-m5-u-boot.dtsi`)

| Item | Value |
|---|---|
| `ethmac` | `/soc/ethernet@ff3f0000`, `compatible = "amlogic,meson-g12a-dwmac", "snps,dwmac-3.70a", "snps,dwmac"`, `reg` 0xFF3F_0000/0x1_0000 and 0xFF63_4540/0x8 |
| Interrupt | `GIC_SPI 8 IRQ_TYPE_LEVEL_HIGH`, name `macirq` (INTID 40) |
| Clocks | `stmmaceth` = CLKID_ETH (HHI_GCLK_MPEG1 bit 3, parent clk81), `clkin0` = FCLK_DIV2 (1 GHz), `clkin1` = MPLL2, `timing-adjustment` = FCLK_DIV2 |
| FIFOs | `rx-fifo-depth = <4096>`, `tx-fifo-depth = <2048>` |
| Power domain | SM1: `power-domains = <&pwrc PWRC_SM1_ETH_ID>` (id 6) |
| Resets | **none**: the node has no `resets` property. Neither Linux nor U-Boot touches RESET_ETHERNET (43) |
| `dma-coherent` / `dma-ranges` | absent (non-coherent, 1:1 addresses) |
| Board | `phy-mode = "rgmii-txid"`, `phy-handle = <&external_phy>`, `pinctrl-0 = <&eth_pins>, <&eth_rgmii_pins>` |
| U-Boot additions | `snps,reset-gpio = <&gpio GPIOZ_15 (GPIO_ACTIVE_LOW | GPIO_OPEN_DRAIN)>`, `snps,reset-delays-us = <0 10000 1000000>`, `snps,reset-active-low` |
| MDIO | `mdio0` (`snps,dwmac-mdio`) inside `ethmac`; mux `eth_phy` with `mdio-parent-bus = <&mdio0>`, clocks `pclk` = CLKID_ETH_PHY (HHI_GCLK_MPEG0 bit 4), `clkin0` = xtal, `clkin1` = MPLL_50M; children `ext_mdio: mdio@0` (reg 0) and `int_mdio: mdio@1` (reg 1, internal 10/100 PHY `ethernet-phy@8`, SPI 9) |
| PHY | `ext_mdio/ethernet-phy@0`: comment "Realtek RTL8211F (0x001cc916)", `reg = <0>`, `max-speed = <1000>`, `interrupt-parent = <&gpio_intc>`, `interrupts = <IRQID_GPIOZ_14 IRQ_TYPE_LEVEL_LOW>` (IRQID_GPIOZ_14 = 26) |
| Alias | `ethernet0 = &ethmac` (U-Boot writes the MAC address through this alias, A.11) |
| Line names | GPIOZ_0 ETH_MDIO, Z_1 ETH_MDC, Z_2 ETH_RXCLK, Z_3 ETH_RX_DV, Z_4..7 ETH_RXD0..3, Z_8 ETH_TXCLK, Z_9 ETH_TXEN, Z_10..13 ETH_TXD0..3, Z_14 ETH_INTR, Z_15 ETH_NRST |

## A.2 Platform bring-up, literal sequence

From Linux `meson_ee_pwrc_on` (`meson-ee-pwrc.c`), `meson8b_dwmac_probe` and helpers
(`dwmac-meson8b.c`), `g12a_mdio_mux_probe` / `g12a_enable_external_mdio`
(`mdio-mux-meson-g12a.c`), `stmmac_mdio_reset` semantics as U-Boot implements them in
`__dw_mdio_reset` (`designware.c`), and U-Boot `dwmac_setup_axg` (`dwmac_meson8b.c`).

1. **Ethernet memory power domain (SM1)** (`meson_ee_pwrc_on`, domain "ETH" =
   `MEM_PD("ETH", meson_pwrc_mem_eth)`: memory power-down bits only, no AO sleep/isolation bits,
   no resets, no clocks): wait 20 us; RMW clear HHI_MEM_PD_REG0 (0xFF63_C100) bits 3:2 (0 =
   powered); wait 20 us.
2. **Clock gates**: RMW set HHI_GCLK_MPEG1 (0xFF63_C144) bit 3 (`eth_core`, CLKID_ETH, the
   `stmmaceth` clock, also the MDIO CSR clock) and HHI_GCLK_MPEG0 (0xFF63_C140) bit 4 (`eth_phy`,
   CLKID_ETH_PHY, the mux's `pclk`; Linux `devm_clk_get_enabled(dev, "pclk")`). FCLK_DIV2
   (1 GHz) must be running: its gate is HHI_FIX_PLL_CNTL1 (0xFF63_C2A4) bit 24 (U-Boot
   `clk/meson/g12a.c` gate table); it is on at hand-over because U-Boot's SD driver uses it
   above 16 MHz **(inference)**. MPLL2 (`clkin1`) is not needed: the glue's mux registers only
   `clkin0` as a valid parent (A.2 step 4). The `timing-adjustment` clock is only enabled by Linux
   when PRG_ETH0 bit 13 (ADJ_ENABLE) is used, which it is not here.
3. **No reset line.** The MAC is reset by the DMA software reset (A.8). Do not pulse reset 43
   (no source uses it; effect **(unverified)**). Optionally check that the level register
   0xFFD0_1084 bit 11 reads 1 (released).
4. **PRG_ETH0 (0xFF63_4540)**: write **0x0000_1601** (computed; identical to what both Linux and
   U-Boot end up with for `rgmii-txid`):

   | Bits | Field (Linux name) | Value | Source |
   |---|---|---|---|
   | 2:0 | PRG_ETH0_EXT_PHY_MODE (PHY interface select) | 1 = `PHY_INTF_SEL_RGMII` (0 GMII/MII, 4 RMII) | `meson_axg_set_phy_mode`; U-Boot `AXG_ETH_REG_0_PHY_INTF_RGMII` = BIT(0) |
   | 4 | CLK_M250_SEL | 0 = fclk_div2 (1 GHz); 1 = mpll2 (not registered as a usable parent) | `meson8b_init_rgmii_tx_clk` |
   | 6:5 | TXDLY (MAC-side TX clock delay, 2 ns steps: 0 = 0 ns ... 3 = 6 ns) | **0** for `rgmii-txid` (the PHY adds the TX delay) | `meson8b_init_rgmii_delays` (`delay_config = rx_adj_config` = 0) |
   | 9:7 | CLK_M250_DIV | 4: 1 GHz / 4 = 250 MHz, then a fixed /2 = **125 MHz** RGMII TX clock (div table 2..7, value = divisor) | `clk_set_rate(rgmii_tx_clk, 125 MHz)`; U-Boot `TX_RATIO(4)` |
   | 10 | RGMII_TX_CLK_EN | 1 | gate `rgmii_tx_en` |
   | 11 | INVERTED_RMII_CLK | 0 (RMII only) | `meson8b_init_prg_eth` |
   | 12 | TX_AND_PHY_REF_CLK (TX_CLK and PHY_REF_CLK generator enable) | 1 | `meson8b_init_prg_eth` |
   | 13 | ADJ_ENABLE (RX re-timing logic) | 0 | `meson8b_init_rgmii_delays` |
   | 14 | ADJ_SETUP | 0 | same |
   | 19:15 | ADJ_DELAY | 0 | same |
   | 24:20 | ADJ_SKEW | 0 | same |

   The block switches the TX clock to 25 MHz / 2.5 MHz by itself at 100 / 10 Mbit/s (Linux
   comment in `meson8b_init_prg_eth`; the glue has no `fix_mac_speed` / `set_clk_tx_rate`).
   Linux does RMW of these fields; U-Boot ORs 0x1601 into whatever was there (`setbits_le32`).
   Writing the whole word is safer than either.
5. **PRG_ETH1 (0xFF63_4544)**: RMW bits 19:16 (CFG_RXCLK_DLY, RX clock delay in 200 ps steps,
   0..3000 ps) = **0**. `meson_g12a_dwmac_data.has_prg_eth1_rgmii_rx_delay = true`, and the tree
   has no `rx-internal-delay-ps` / `amlogic,rx-delay-ns`, so `rx_delay_ps` = 0. U-Boot never
   touches PRG_ETH1.
6. **MDIO multiplexer: select the external bus** (`g12a_enable_external_mdio`): write
   ETH_PHY_CNTL2 (0xFF64_C088) = **0x0000_0000**. That is the whole selection. Linux then
   disables the internal PHY's PLL if it was enabled (`g12a_ephy_pll_disable`: RMW on
   ETH_PLL_CTL0 (0xFF64_C044) clear bit 28 EN, set bit 29 RST). See A.4.
7. **Pins** (A.3): GPIOZ_0..13 to function 1 (`eth`), drive strength code 3 (4 mA), pull
   disabled; GPIOZ_14 GPIO input (PHY interrupt); GPIOZ_15 GPIO (PHY reset).
8. **PHY hardware reset on GPIOZ_15** (U-Boot DT only; `__dw_mdio_reset`, called from the MDIO
   bus's post-probe `dm_mdio_reset`): with `snps,reset-active-low` the logical "asserted" level
   is electrical low. Sequence with `snps,reset-delays-us = <0 10000 1000000>`:
   drive high (released), wait 0 us; drive **low** (reset asserted), wait **10 ms**; release
   (high), wait **1 s** before the first MDIO access. The DT also says open-drain: emulate it by
   driving 0 for "low" and switching the pin to input (direction bit = 1) for "high", relying on
   the board's pull-up **(unverified that a pull-up exists; driving high is the fallback)**.
9. **PHY interrupt**: GPIOZ_14, level low, through `gpio_intc` (8 channels on SPI 64..71). A
   polled driver ignores it and reads the PHY every 0.5 to 1 s.
10. Then: MDIO access to the PHY (A.9, A.10), MAC/DMA initialisation (A.8).

## A.3 GPIO bank Z registers (`pinctrl-meson-g12a.c` tables, `pinctrl-meson.c`, `pinctrl-meson-axg-pmx.c`)

Bank Z descriptor: pull-enable reg 4, pull reg 4, dir reg 12, out reg 13, in reg 14, drive reg 5,
all bit offset 0; mux bank reg 6, offset 0. Register = region base + reg x 4; bit = (pin -
GPIOZ_0) x stride (1 for pull/dir/out/in, 2 for drive, 4 for mux; mux and drive roll into the next
register after 32 bits).

| Function | Address | Pins and bits | Value |
|---|---|---|---|
| Mux Z_0..Z_7 | 0xFF63_46D8 | nibble per pin | **0x1111_1111** (function 1 = `eth` for all eight: MDIO, MDC, RX_CLK, RX_DV, RXD0..3) |
| Mux Z_8..Z_15 | 0xFF63_46DC | Z_8 bits 3:0 ... Z_13 bits 23:20, Z_14 bits 27:24, Z_15 bits 31:28 | bits 23:0 = 0x11_1111 (TX_CLK, TX_EN, TXD0..3), bits 31:24 = 0x00 (Z_14, Z_15 GPIO) |
| Drive strength | 0xFF63_4754 | Z_n bits 2n+1:2n | code 3 (= `MESON_PINCONF_DRV_4000UA`; 0 = 0.5 mA, 1 = 2.5 mA, 2 = 3 mA) for Z_0..13: bits 27:0 = 0x0FFF_FFFF |
| Pull enable | 0xFF63_4530 | bit n | clear bits 13:0 (`bias-disable` on both groups) |
| Pull direction | 0xFF63_44F8 | bit n | 1 = up (unused for Z_0..13) |
| Direction | 0xFF63_4470 | bit n | **0 = output, 1 = input**. Z_14 = 1. Z_15 = 0 while driving low |
| Output | 0xFF63_4474 | bit n | Z_15 value |
| Input | 0xFF63_4478 | bit n | Z_14 level (0 = PHY interrupt pending) |

Linux order for an output: write the output value, then clear the direction bit.

## A.4 MDIO multiplexer (`mdio-mux-meson-g12a.c`, U-Boot `mdio_mux_meson_g12a.c`)

Registers at 0xFF64_C000 +:

| Offset | Name | Fields |
|---|---|---|
| 0x40 | ETH_PLL_STS | - |
| 0x44 | ETH_PLL_CTL0 | bit 30 LOCK_DIG, bit 29 RST, bit 28 EN, bit 23 SEL (input mux: 0 = xtal `clkin0`, 1 = MPLL_50M `clkin1`), bits 14:10 N, bits 8:0 M; rate = parent x M / N |
| 0x48..0x60 | ETH_PLL_CTL1..7 | analog settings |
| 0x80 | ETH_PHY_CNTL0 | internal PHY ID, Linux writes 0x3301_0180 (`EPHY_G12A_ID`) |
| 0x84 | ETH_PHY_CNTL1 | 2:0 ST_MODE, 7:3 ST_PHYADD (8), 15:14 MII_MODE (1 = RMII), 16 CLK_EN, 17 CLKFREQ, 18 PHY_ENB |
| 0x88 | ETH_PHY_CNTL2 | bit 5 USE_INTERNAL, bit 6 SMI_SRC_MAC, bit 9 RX_CLK_EPHY |

- **External bus (what this board needs)**: ETH_PHY_CNTL2 = 0. Both Linux and U-Boot write
  exactly this and nothing else. Linux's `mdio_mux_init` starts with "no child selected", so the
  first access to `ext_mdio` performs this write.
- **Internal PHY path (must not be selected)**: Linux `g12a_enable_internal_mdio` enables the
  ePHY PLL, writes CNTL0 = 0x3301_0180, CNTL1 = ST_MODE 3 | PHYADD 8 | MII_MODE 1 | CLK_EN |
  CLKFREQ, CNTL2 = 0x0000_0260 (bits 5, 6, 9), then sets CNTL1 bit 18 and waits 10 ms. With
  CNTL2 bits 5/6/9 set, the MAC's MDIO and RX clock go to the internal 10/100 PHY at address 8,
  and the RTL8211F at address 0 disappears from the bus.
- ePHY PLL: Linux's `.init` writes CTL0 = 0x29C0_040A, CTL1 = 0x927E_0000, CTL2 = 0xAC5F_49E5,
  CTL3 = 0, CTL4 = 0, CTL5 = 0x2020_0000, CTL6 = 0x0000_C002, CTL7 = 0x0000_0023 at clock
  registration, but only enables it for the internal path. **U-Boot's mux probe writes the same
  values and then CTL0 = 0x39C0_040A, 0x19C0_040A, i.e. it leaves the ePHY PLL running even though
  the external bus is used.** The external path does not need it; disabling it (CTL0 clear bit
  28, set bit 29, as Linux does) is optional.

## A.5 MAC registers (GMAC base 0xFF3F_0000; `dwmac1000.h`, `dwmac1000_core.c`, `dwmac_lib.c`, U-Boot `designware.h`)

| Offset | Register | Fields a driver needs |
|---|---|---|
| 0x00 | MAC Configuration (GMAC_CONTROL) | bit 2 **RE** (receiver enable), bit 3 **TE** (transmitter enable), bit 10 IPC (checksum offload), bit 11 **DM** (1 = full duplex), bit 12 LM (loopback), bit 13 DO (disable receive own; U-Boot sets it), bit 14 **FES** (speed in MII mode: 0 = 10, 1 = 100), bit 15 **PS** (port select: 0 = GMII/1000, 1 = MII/10-100), bit 16 DCRS (disable carrier sense), bits 19:17 IFG, bit 20 JE (jumbo), bit 21 BE (frame burst), bit 22 JD (jabber disable), bit 27 2K (2000-byte frames) |
| 0x04 | Frame Filter | bit 0 PR (promiscuous), bit 2 HMC (hash multicast), bit 4 PM (pass all multicast), bit 7 PCF (pass control frames), bit 10 HPF (hash or perfect), bit 31 RA (receive all). Reset value 0 = perfect filtering on address 0, broadcast accepted **(broadcast default: databook, unverified)** |
| 0x08 / 0x0C | Hash Table High / Low | 64-bin multicast hash: bin = top 6 bits of bitrev32(~crc32_le(~0, addr, 6)); bin bit 5 selects High (1) or Low (0), bits 4:0 the bit (`dwmac1000_set_filter`, `mcbitslog2` = 6) |
| 0x10 | GMII Address | bit 0 **GB** (busy), bit 1 **GW** (1 = write), bits 5:2 **CR** (CSR clock range), bits 10:6 **GR** (PHY register), bits 15:11 **PA** (PHY address) |
| 0x14 | GMII Data | bits 15:0 |
| 0x18 | Flow Control | bit 1 TFE, bit 2 RFE, bit 3 UP (unicast pause detect), bits 31:16 PT (pause time). Linux writes UP always plus RFE/TFE and PT per negotiation (`dwmac1000_flow_ctrl`); 0 is fine for a minimal driver |
| 0x1C | VLAN Tag | Linux writes 0 when VLAN support is built |
| 0x20 | Version | bits 7:0 SNPSVER, bits 15:8 USERVER. Expected 0x37 / 0x11 (Linux log on an Odroid-N2, same IP at the same address: "User ID: 0x11, Synopsys ID: 0x37") |
| 0x24 | Debug | MTL/MAC state (`dwmac1000_debug`), read-only |
| 0x2C | PMT Control/Status | Linux writes 0 unless Wake-on-LAN; reading clears PMT interrupt status |
| 0x30 / 0x34 | LPI Control/Status, LPI Timer | EEE; leave alone |
| 0x38 | Interrupt Status | bit 0 RGMII/SMII status change (cleared by reading 0xD8), bit 1 PCS link, bit 2 PCS AN, bit 3 PMT, bit 4 MMC summary **(unverified)**, bit 5 MMC RX, bit 6 MMC TX, bit 7 MMC RX checksum offload, bit 9 timestamp, bit 10 LPI |
| 0x3C | Interrupt Mask | bit 0 RGMII, bit 1 PCS link, bit 2 PCS AN, bit 3 PMT, bit 9 timestamp; 1 = masked. Linux writes **0x0000_0207** (`GMAC_INT_DEFAULT_MASK`: RGMII, PCS link, PCS AN, timestamp) in `dwmac1000_core_init` |
| 0x40 / 0x44 | MAC Address 0 High / Low | High: bits 15:0 = addr[5] << 8 | addr[4], bit 31 AE ("address enable"; read-only 1 for address 0, Linux writes it anyway). Low: addr[3] << 24 | addr[2] << 16 | addr[1] << 8 | addr[0] (`stmmac_set_mac_addr`). **Cleared by the DMA software reset** (U-Boot comment): rewrite after every reset |
| 0x48.. / 0x800.. | MAC Address 1..15 / 16..31 | High 0x40 + n x 8, Low 0x44 + n x 8 (n < 16); bit 31 AE must be set to use them |
| 0xD8 | RGMII/SMII status (GMAC_RGSMIIIS) | bits 15:0 link status from in-band signalling; reading clears interrupt status bit 0 |
| 0x100 | MMC Control (counter block base 0x100 on 3.x, `MMC_GMAC3_X_OFFSET`) | Linux writes 0x35 (counter reset, reset-on-read, preset, full/half preset) when counters exist |
| 0x104 / 0x108 | MMC RX / TX interrupt status | |
| 0x10C / 0x110 | **MMC RX / TX interrupt mask** | Linux writes **0xFFFF_FFFF** to both |
| 0x200 / 0x208 | **MMC RX IPC interrupt mask** / status | Linux writes **0xFFFF_FFFF** to 0x200 |

Speed and duplex (`dwmac1000_setup`, applied by `stmmac_mac_link_up`): speed mask = PS | FES;
**1000 Mbit/s: PS = 0, FES = 0; 100: PS = 1, FES = 1; 10: PS = 1, FES = 0**; DM = 1 for full
duplex. `GMAC_CORE_INIT` sets JD | BE | DCRS | PS (0x0061_8000) at init, so PS must be cleared
when the link comes up at gigabit.

Interrupts from the MAC block: PMT, RGMII and MMC counter interrupts all OR into the DMA status
bits GPI (28), GLI (26) and GMI (27). **MMC counter interrupts must be masked** (0x10C, 0x110,
0x200 = 0xFFFF_FFFF) if SPI 8 is ever enabled; Linux masks them unconditionally in
`stmmac_mmc_setup`. The RGMII status interrupt is unmasked by reset (Linux comment "Reading
RGSMIIIS clears the interrupt the MAC reset unmasks"); mask it (bit 0 of 0x3C). PMT stays
unmasked in Linux but never fires unless PMT 0x2C enables wake-up. A fully polled driver can
write 0x3C = 0x0000_020F and ignore the MAC interrupt.

MDIO clock range (A.9): the CSR clock is CLKID_ETH = clk81. Linux picks CR from its rate
(`stmmac_clk_csr_set`): > 150 MHz and <= 250 MHz gives **CR = 4 (MDC = clk_csr / 102)**; 100..150
gives 1 (/62); 60..100 gives 0 (/42); 35..60 gives 3 (/26); 20..35 gives 2 (/16); 250..300
gives 5 (/124). U-Boot hard-codes `MII_CLKRANGE_150_250M` (CR = 4). clk81 is expected to be
166.67 MHz (MDC about 1.6 MHz) **(rate set by firmware, unverified)**; CR = 4 is right for any
clk81 between 150 and 250 MHz.

## A.6 DMA registers (GMAC base + 0x1000; `dwmac_dma.h`, `dwmac1000.h`, `dwmac1000_dma.c`, `dwmac_lib.c`, `common.h`)

| Offset | Register | Fields |
|---|---|---|
| 0x1000 | Bus Mode | bit 0 **SWR** (software reset, self-clearing), bit 1 DA (arbitration), bits 6:2 DSL (descriptor skip length, ring mode), bit 7 **ATDS** (alternate descriptor size, 8-word descriptors; only with enhanced descriptors), bits 13:8 **PBL**, bits 15:14 PR (RX:TX priority ratio, U-Boot `PRIORXTX_41` = 3), bit 16 **FB** (fixed burst), bits 22:17 RPBL, bit 23 USP (use separate PBL: PBL for TX, RPBL for RX), bit 24 PBLx8 (multiply PBL by 8; "4xPBL" before core 3.50), bit 25 AAL (address-aligned beats), bit 26 MB (mixed burst) |
| 0x1004 | Transmit Poll Demand | write any value (Linux 1, U-Boot 0xFFFF_FFFF) to restart a suspended TX DMA |
| 0x1008 | Receive Poll Demand | write any value to restart a suspended RX DMA |
| 0x100C | Receive Descriptor List Address | 32-bit physical address of the first RX descriptor (`lower_32_bits`) |
| 0x1010 | Transmit Descriptor List Address | same for TX |
| 0x1014 | Status | see table below |
| 0x1018 | Operation Mode (CSR6) | bit 1 **SR** (start/stop receive), bit 2 OSF (operate on second frame), bits 4:3 RTC (RX threshold: 0 = 64, 1 = 32, 2 = 96, 3 = 128 bytes), bit 8 EFC (hardware flow control), bits 10:9 + 23 RFA, bits 12:11 + 22 RFD, bit 13 **ST** (start/stop transmit), bits 16:14 TTC (TX threshold: 0 = 64, 1 = 128, 2 = 192, 3 = 256, 4 = 40, 5 = 32, 6 = 24, 7 = 16), bit 20 **FTF** (flush TX FIFO, self-clearing), bit 21 **TSF** (TX store-and-forward), bit 24 DFF (disable flushing of received frames), bit 25 **RSF** (RX store-and-forward), bit 26 DT (do not drop TCP/IP checksum-error frames; Linux sets it only with enhanced descriptors) |
| 0x101C | Interrupt Enable | bit 0 TIE, bit 5 UNE, bit 6 RIE, bit 13 FBE, bit 15 AIE, bit 16 NIE (Linux names); the other bits mirror the status bit positions **(databook, unverified)**. 0 = all off (polled) |
| 0x1020 | Missed Frame and Buffer Overflow Counter | read-only, clears on read **(clear-on-read: databook, unverified)** |
| 0x1024 | Receive Interrupt Watchdog Timer (RIWT) | Linux writes 0xA0 (`DEF_DMA_RIWT`) because the core is >= 3.50 ("Enable RX Mitigation via HW Watchdog Timer") |
| 0x1028 | AXI Bus Mode | bits 7:1 BLEN4..BLEN256, bits 19:16 RD_OSR_LMT, bits 23:20 WR_OSR_LMT, bit 13 1KBBE, bit 0 UNDEF (read-only, inverse of Bus Mode FB). **Linux writes it only with `snps,axi-config`, which this tree lacks: leave at reset value.** U-Boot does not write it either |
| 0x1048 | Current Host TX Descriptor | read-only |
| 0x104C | Current Host RX Descriptor | read-only |
| 0x1050 | Current Host TX Buffer Address | read-only |
| 0x1054 | Current Host RX Buffer Address | read-only |
| 0x1058 | HW Feature | bit 0 10/100, 1 1000, 2 half duplex, 4 hash filter, 5 extra MAC addresses, 6 PCS, 8 SMA (MDIO), 9 PMT remote wake, 10 PMT magic packet, 11 MMC counters, 12 timestamp v1, 13 timestamp v2, 14 EEE, 15 AV, 16 TX COE, 17 RX COE type 1, 18 RX COE type 2, 19 RX FIFO > 2048, 21:20 extra RX channels, 23:22 extra TX channels, **24 ENHDESSEL (alternate/enhanced descriptors)**, 30:28 active PHY interface |

**DMA Status (0x1014)**:

| Bit | Name | Class (Linux handling in `dwmac_dma_interrupt`) |
|---|---|---|
| 0 | TI transmit interrupt (a frame with TDES1 IC completed) | normal |
| 1 | TPS transmit process stopped | abnormal (Linux: hard TX error) |
| 2 | TU transmit buffer unavailable (TX DMA suspended on a CPU-owned descriptor) | normal **(class per databook, unverified)** |
| 3 | TJT transmit jabber timeout | abnormal |
| 4 | OVF receive overflow | abnormal |
| 5 | UNF transmit underflow | abnormal (Linux bumps the TX threshold) |
| 6 | RI receive interrupt | normal |
| 7 | RU receive buffer unavailable (RX DMA suspended on a CPU-owned descriptor) | abnormal |
| 8 | RPS receive process stopped | abnormal |
| 9 | RWT receive watchdog timeout | abnormal |
| 10 | ETI early transmit | abnormal |
| 13 | FBI fatal bus error (DMA stops; needs a software reset) | abnormal |
| 14 | ERI early receive | normal |
| 15 | AIS abnormal interrupt summary | |
| 16 | NIS normal interrupt summary | |
| 19:17 | RS receive process state: 0 stopped, 1 fetching descriptor, 2 reserved, 3 waiting for packet, 4 suspended (no buffer), 5 closing descriptor, 6 flushing (from Linux's debug table: "flushing the current frame"), 7 transferring to memory | |
| 22:20 | TS transmit process state: 0 stopped, 1 fetching descriptor, 2 waiting for status, 3 reading data into the FIFO, 6 suspended (underflow or unavailable descriptor), 7 closing descriptor | |
| 26 | GLI line interface (MAC RGMII status) | not masked here, mask at the MAC |
| 27 | GMI MMC counter interrupt | mask at 0x10C/0x110/0x200 |
| 28 | GPI PMT interrupt | mask at the MAC |

Clearing: write 1 to the bits to clear; Linux writes `status & 0x1FFFF` (bits 16:0, including the
NIS/AIS summaries). Bits 19:17, 22:20 and 26..28 are not write-1-to-clear.

Software reset (`dwmac_dma_reset`): RMW set Bus Mode bit 0, then poll until it reads 0; Linux polls
every 10 ms for up to 200 ms, U-Boot every 100 ms for up to 3 s. **The reset only completes with
the RX clock from the PHY running** (Linux comment in `stmmac_hw_setup`: "clk_rx_i must be running
for reset to complete"): the PHY must be out of reset and not stopping RXC (A.10, ALDPS). U-Boot
clears MAC Configuration bit 15 (PS) before the reset for RGMII (it sets it only for MII). The
reset clears the MAC address registers and the bus mode configuration.

### Descriptor format: normal, not enhanced

Linux decides in `stmmac_hw_init`: if the HW Feature register is non-zero, `enh_desc` = bit 24
(ENHDESSEL); `stmmac_dwmac1_quirks` then prints "Normal descriptors" or
"Enhanced/Alternate descriptors". Linux boot logs from Amlogic boards with this MAC at this address
(Odroid-N2, G12B; and a GXL board) show "DMA HW capability register supported", "COE Type 2",
"**Normal descriptors**", "**Ring mode enabled**", "Enable RX Mitigation via HW Watchdog
Timer". U-Boot uses the normal layout too (`CONFIG_DW_ALTDESCRIPTOR` is only selected by the
SoCFPGA glue). Therefore: **normal 4-word (16-byte) descriptors, ATDS = 0, no extended words.** A
driver should read 0x1058 bit 24 once and refuse to run if it reads 1. That SM1 reports the same as
G12B is **(unverified on SM1 hardware)**; the IP block and the Linux/U-Boot drivers are shared.

## A.7 Normal descriptors (`descs.h`, `norm_desc.c`, `descs_com.h`, `ring_mode.c`; U-Boot `designware.h`)

Each descriptor is four 32-bit words: DES0 status (bit 31 OWN), DES1 control and sizes, DES2
buffer 1 address, DES3 buffer 2 address (ring mode) or next-descriptor address (chain mode).

**TX descriptor**

| Word | Bits | Field |
|---|---|---|
| TDES0 | 31 | OWN: 1 = owned by DMA; the DMA clears it when done |
| | 17 | TTSS timestamp status |
| | 16 | IHE IP header error (checksum offload) |
| | 15 | ES error summary |
| | 14 | JT jabber timeout |
| | 13 | FF frame flushed |
| | 12 | PCE payload checksum error |
| | 11 | LC loss of carrier |
| | 10 | NC no carrier |
| | 9 | LC late collision |
| | 8 | EC excessive collisions |
| | 7 | VF VLAN frame |
| | 6:3 | CC collision count |
| | 2 | ED excessive deferral |
| | 1 | UF underflow error |
| | 0 | DB deferred |
| TDES1 | 31 | IC interrupt on completion (sets DMA status TI) |
| | 30 | **LS** last segment |
| | 29 | **FS** first segment |
| | 28:27 | CIC checksum insertion (0 = off, 3 = full); Linux uses 3 only with TX COE |
| | 26 | DC disable CRC |
| | 25 | **TER** transmit end of ring (ring mode: last descriptor) |
| | 24 | **TCH** second address chained (chain mode) |
| | 23 | DP disable padding |
| | 22 | TTSE timestamp enable |
| | 21:11 | TBS2 buffer 2 size |
| | 10:0 | **TBS1** buffer 1 size (max 2047) |
| TDES2 | 31:0 | buffer 1 physical address |
| TDES3 | 31:0 | buffer 2 address (ring mode) or next descriptor (chain mode) |

Status is only valid in the descriptor that has LS set (`ndesc_get_tx_status`). Padding to the
60-byte minimum is done by the MAC unless DP is set; U-Boot zero-pads short frames to 60 bytes in
software anyway.

**RX descriptor**

| Word | Bits | Field |
|---|---|---|
| RDES0 | 31 | OWN: 1 = owned by DMA |
| | 30 | AFM / DA filter fail |
| | 29:16 | **FL** frame length in bytes, **including the 4-byte FCS** (Linux subtracts `ETH_FCS_LEN`; with RX COE type 1 another 2 bytes, not used here) |
| | 15 | **ES** error summary |
| | 14 | DE descriptor error |
| | 13 | SAF source address filter fail |
| | 12 | LE length error |
| | 11 | OE overflow error |
| | 10 | VLAN tag |
| | 9 | **FS** first descriptor of the frame |
| | 8 | **LS** last descriptor of the frame (FL valid only here) |
| | 7 | IPC checksum error / giant frame |
| | 6 | LC late collision |
| | 5 | FT frame type |
| | 4 | RWT receive watchdog timeout |
| | 3 | RE receive (MII) error |
| | 2 | DE dribble bit |
| | 1 | **CE CRC error** |
| | 0 | payload checksum error (with IPC) |
| RDES1 | 31 | DIC disable interrupt on completion |
| | 25 | **RER** receive end of ring |
| | 24 | **RCH** second address chained |
| | 21:11 | RBS2 buffer 2 size |
| | 10:0 | **RBS1** buffer 1 size (max 2047) |
| RDES2 | 31:0 | buffer 1 physical address |
| RDES3 | 31:0 | buffer 2 address (ring) or next descriptor (chain) |

Ring versus chain:

- **Ring (Linux)**: descriptors contiguous; DSL (bus mode bits 6:2) left at 0 by Linux, so the
  stride is 16 bytes; the last descriptor has TER (TDES1 bit 25) / RER (RDES1 bit 25). Linux
  default ring length 512 (`DMA_DEFAULT_RX_SIZE`/`TX_SIZE`), RX buffer size 1536
  (`DEFAULT_BUFSIZE` for MTU 1500: 1500 + 14 + 8 + 4 = 1526 <= 1536), so RDES1 = 1536 (| RER on
  the last one). DES3 unused for these sizes.
- **Chain (U-Boot)**: every descriptor has TCH / RCH (bit 24) and DES3 = physical address of the
  next descriptor; the last points back to the first. U-Boot uses 16 TX and 16 RX descriptors,
  each padded to 64 bytes (`__aligned(ARCH_DMA_MINALIGN)`), 2048-byte buffers, RBS1 = 1600
  (`MAC_MAX_FRAME_SZ`). Chain mode makes cache-line-sized descriptor spacing trivial; in ring mode
  a 64-byte stride would need DSL, whose unit depends on the AXI data width **(unverified)**.

Linux's TX setup for one frame in one buffer (`ndesc_prepare_tx_desc`, `norm_set_tx_desc_len_on_ring`):
TDES1 = FS | LS | (IC) | (TER kept) | length; TDES2 = buffer; then set TDES0 OWN last (after a
write barrier), then write the TX poll demand. U-Boot's equivalent: TDES1 = (TCH kept) | LS | FS |
length; TDES0 = OWN; cache clean of buffer and descriptor; write 0x1004.

## A.8 Initialisation order

### Linux (`stmmac_open` -> `__stmmac_open` -> `stmmac_hw_setup`)

1. `stmmac_init_dma_engine`: `stmmac_reset` = DMA software reset (A.6), needs RX clock.
2. `dwmac1000_dma_init_channel` (RMW of Bus Mode after the reset): PBL (13:8) = 8, RPBL (22:17) =
   8 (`DEFAULT_DMA_PBL`, no `snps,pbl`), USP (bit 23) = 1, PBLx8 (bit 24) = 1 (no
   `snps,no-pbl-x8`), FB (bit 16) = 0 (no `snps,fixed-burst`), MB = 0, AAL (bit 25) = 0, ATDS = 0
   (normal descriptors). Result **0x0190_0800 (computed, assuming the post-reset value has no
   other bits set)**. Then Interrupt Enable = 0x0001_A061 (`DMA_INTR_DEFAULT_MASK`: NIE, AIE, FBE,
   UNE, RIE, TIE) immediately reduced to 0x0001_A020 by `stmmac_disable_dma_irq` (RIE/TIE come
   back when NAPI runs).
3. RX descriptor list address -> 0x100C; TX descriptor list address -> 0x1010.
4. `stmmac_set_umac_addr`: MAC address 0 (0x40/0x44).
5. `dwmac1000_core_init`: MAC Configuration |= JD | BE | DCRS | PS (0x0061_8000) (plus 2K/JE for
   MTU > 1500); Interrupt Mask (0x3C) = 0x0000_0207.
6. `stmmac_rx_ipc`: MAC Configuration bit 10 IPC = 1 (RX COE type 2 present).
7. `stmmac_mac_set(true)`: MAC Configuration |= RE | TE.
8. `stmmac_dma_operation_mode`: TX COE present, so TX and RX store-and-forward:
   CSR6 |= TSF | OSF (TX), |= RSF | DFF (RX); RX FIFO 4096 >= 4096, so flow control:
   EFC = 1, RFA = full - 1 KiB (0), RFD = full - 2 KiB (bit 11). Result before start
   **0x0320_0904 (computed)**.
9. `stmmac_mmc_setup`: MMC masks 0x10C, 0x110, 0x200 = 0xFFFF_FFFF; MMC Control 0x100 = 0x35.
10. RIWT 0x1024 = 0xA0.
11. `stmmac_start_all_dma`: CSR6 |= SR (RX first), then |= ST. CSR6 = **0x0320_2906
    (computed)**.
12. Later, `ndo_set_rx_mode` writes the frame filter (normally HPF = 0x400, plus hash bits).
13. On link up (`stmmac_mac_link_up`): clear PS | FES, set the speed bits (A.5), DM per duplex,
    flow-control register, write MAC Configuration, then RE | TE again. On link down
    (`stmmac_mac_link_down`): clear RE | TE.

Stop (`__stmmac_release` -> `stmmac_stop_all_dma`): PHY stopped first, interrupts freed, then
CSR6 clear SR (all RX channels), then clear ST (all TX channels), then the descriptor memory is
freed. MAC RE/TE were cleared by the link-down path. Linux does not flush the TX FIFO on stop
(`dwmac_dma_flush_tx_fifo`, CSR6 bit 20 poll, exists but is not used here).

### U-Boot (`designware_eth_init`, `designware_eth_enable`, `_dw_eth_halt`)

1. Bus Mode |= SWR; MAC Configuration clear PS (RGMII); poll SWR = 0 (100 ms steps, 3 s).
2. MAC address 0 rewritten (the reset cleared it).
3. RX ring (chain), RX list address; TX ring (chain), TX list address.
4. Bus Mode = FB | PR 4:1 | PBL 8 = **0x0001_C800 (computed)**.
5. CSR6 |= FTF (bit 20, not polled) | TSF (bit 21, `STOREFORWARD`: TX store-and-forward only, RX
   stays in threshold mode with RTC = 0, 64 bytes); then CSR6 |= SR | ST.
6. PHY start-up and link wait (A.10), then MAC Configuration |= BE | DO, PS per speed (cleared for
   1000), FES for 100, DM for full duplex; then RE | TE.
7. Halt: MAC Configuration clear RE | TE; CSR6 clear SR | ST. Interrupt Enable never written
   (polled), frame filter never written (reset value).

### Recommended minimal sequence for RustPi (combining the above)

1. A.2 steps 1 to 9 (power, gates, PRG_ETH0/1, mux, pins, PHY reset, 1 s wait).
2. PHY set-up over MDIO (A.10): page 0, TX delay on, RX delay off, PME off, advertise, restart
   autonegotiation.
3. Wait for link (BMSR bit 2 set on the second read), read speed/duplex (PHYSR 0x1A).
4. DMA software reset; poll <= 200 ms (fail = no RX clock from the PHY).
5. Bus Mode = 0x0190_0800 (Linux) or 0x0001_C800 (U-Boot). Interrupt Enable (0x101C) = 0.
6. Rings in DMA-visible memory (A.12), list addresses 0x100C / 0x1010.
7. MAC address 0 High/Low; Frame Filter = 0 (or PM = bit 4 to receive multicast); Interrupt
   Mask 0x3C = 0x20F; MMC masks 0x10C / 0x110 / 0x200 = 0xFFFF_FFFF.
8. MAC Configuration = JD | BE | DCRS | DM | speed bits, IPC = 0: at 1000 full
   **0x0061_0800**, 100 full 0x0061_C800, 10 full 0x0061_8800 (computed).
9. CSR6 = TSF | OSF | RSF (0x0220_0004); then set SR, then ST (0x0220_2006).
10. MAC Configuration |= RE | TE (e.g. 0x0061_080C at 1000 full).
11. TX: fill buffer, clean cache, TDES1, TDES2, then TDES0 = OWN, clean descriptor, DSB, write
    0x1004. RX: poll RDES0 OWN = 0 (after invalidate), check FS, LS, ES, take FL - 4 bytes, give
    the descriptor back (OWN = 1, clean), write 0x1008 if DMA Status RU was set (clear RU).
12. On a speed change: rewrite PS/FES/DM in MAC Configuration (with RE/TE briefly cleared, as
    Linux's link down/up does). PRG_ETH0 needs no change.

## A.9 MDIO protocol (`stmmac_mdio.c`, U-Boot `dw_mdio_read`/`dw_mdio_write`)

GMII Address word = PA << 11 | GR << 6 | CR << 2 | GW << 1 | GB (GB = bit 0 busy).

- Read: wait GB = 0; write the address word with GW = 0, GB = 1; poll GB = 0 (Linux: every
  100 us, 10 ms timeout; U-Boot: every 10 us, 3 s timeout); read GMII Data bits 15:0. Example: PHY
  0, register 2, CR 4 -> 0x0000_0091.
- Write: wait GB = 0; write GMII Data first; write the address word with GW = 1, GB = 1 (PHY 0,
  register 31 -> 0x0000_07D3); poll GB = 0.
- Clause 22 only (Clause 45 bits are GMAC4-only). The MDIO lines reach the RTL8211F only when
  the multiplexer selects the external bus (A.4) and GPIOZ_0/1 are on function 1.

## A.10 The PHY: Realtek RTL8211F (`realtek_main.c`, U-Boot `realtek.c`)

| Item | Value |
|---|---|
| PHY ID | 0x001C_C916 (reg 2 = 0x001C, reg 3 = 0xC916). Linux driver "RTL8211F Gigabit Ethernet", `PHY_ID_MATCH_EXACT(0x001cc916)`. The VD variant is 0x001C_C878 (different CLKOUT register) |
| MDIO address | 0 (`reg = <0>`) |
| Page select | register 0x1F (31): write the page number. Linux `rtl821x_write_page`/`read_page`; pages 0xA42, 0xA43, 0xC44, 0xD04, 0xD05, 0xD08, 0xD09, 0xD8A, 0xD8C are used. Always restore page 0 after paged access |

Registers Linux touches (`rtl8211f_probe`, `rtl8211f_config_init`, `rtl8211f_config_intr`):

| Page | Reg | Bits | What | Value for this board |
|---|---|---|---|---|
| 0xD8A | 0x10 (WOL settings/events) | all | "Disable all PME events" | **0x0000** (probe) |
| 0xD08 | 0x11 (TXCR) | bit 8 TX_DELAY (2 ns RGMII TX clock delay; strap default from RXD1) | `rgmii-txid` | **1** (RMW) |
| 0xD08 | 0x15 (RXCR) | bit 3 RX_DELAY (2 ns RGMII RX clock delay; strap default from RXD0) | `rgmii-txid` | **0** (RMW) |
| 0 | 0x18 (PHYCR1) | bit 1 ALDPS_PLL_OFF, bit 2 ALDPS_ENABLE, bit 12 ALDPS_XTAL_OFF | only set with `realtek,aldps-enable` (absent) | **left as is** |
| 0 | 0x19 (PHYCR2) | bit 0 CLKOUT_EN, bit 3 SYSCLK_SSC_EN, bit 5 PHY_EEE_ENABLE, bit 7 CLKOUT_SSC_EN, bits 13:12 CLKOUT_SSC_CAP | CLKOUT only cleared with `realtek,clkout-disable` (absent); SSC only with `realtek,*-ssc-enable` (absent); bit 5 cleared by `disable_autonomous_eee` when phylib turns autonomous EEE off | left as is (bit 5 possibly cleared by phylib **(inference)**) |
| 0xA42 | 0x12 (INER) | bit 4 link status change, bit 7 PME | interrupt enable (Linux uses the DT interrupt) | **0x0010** with IRQ, 0 when polled |
| 0 (current) | 0x1D (INSR) | same bits | interrupt status; read clears | read once after enabling |
| 0xD04 | 0x10 (LEDCR) | bit 15 mode, per-LED 5-bit fields (bit 0 link 10, 1 link 100, 3 link 1000, 4 activity) | Linux only through the LED framework (no LEDs in this DT) | U-Boot writes **0x617F** ("green LED for Link, yellow LED for Active") |

Link, speed and duplex (Linux `rtlgen_read_status`): first the generic clause-22 path
(`genphy_read_status`: BMSR reg 1 bit 2 link, which latches low and must be read twice; reg 1 bit 5
autonegotiation complete; ANLPAR reg 5, 1000BASE-T status reg 10), then, if the link is up,
**PHYSR = register 0x1A on page 0** (`RTL_PHYSR` = `MII_RESV2`): bit 3 duplex (1 = full), bits 5:4
speed (0 = 10, 1 = 100, 2 = 1000), bit 11 master (1000BASE-T). U-Boot (`rtl8211f_parse_status`)
selects **page 0xA43** first and reads the same register 0x1A, using bit 2 as real-time link status
and bits 5:4, 3 as above; it **leaves page 0xA43 selected** afterwards (only when it started the
network). So write register 0x1F = 0 before anything else. Register 0x1A on page 0 and on page 0xA43
being the same register is **(inference)** from the two drivers.

U-Boot's PHY configuration (`rtl8211f_config`, run at probe by `phy_config`): BMCR (reg 0) =
0x8000 (software reset, not waited for); page 0xD08: reg 0x11 bit 8 set (TX delay for `rgmii-id` /
`rgmii-txid`), reg 0x15 bit 3 cleared (RX delay only for `rgmii-id` / `rgmii-rxid`); page 0;
page 0xD04 reg 0x10 = 0x617F; page 0; `genphy_config_aneg` (advertisement registers 4 and 9 from
`PHY_GBIT_FEATURES`, restart autonegotiation).

Clause-22 registers a driver uses (IEEE 802.3, as phylib uses them): 0 BMCR (bit 15 reset, 12 AN
enable, 11 power down, 10 isolate, 9 restart AN), 1 BMSR (bit 2 link, 5 AN complete), 4 ANAR
(bits 8:5 10/100 abilities, 10/11 pause, selector 1), 5 ANLPAR, 9 GBCR / CTRL1000 (bit 9 1000
full, bit 8 1000 half), 10 GBSR / STAT1000.

Reset timing: only the U-Boot numbers are in the sources: low for 10 ms, then 1 s before MDIO
(A.2 step 8). Datasheet minimums **(unverified, datasheet not read)**.

**Who provides the RGMII RX delay on this board**: neither chip. Linux and U-Boot both clear the
PHY's RXCR bit 3, Linux writes PRG_ETH1 RX delay = 0 and PRG_ETH0 ADJ = 0, U-Boot leaves PRG_ETH1
untouched. With `rgmii-txid` the RX clock-to-data skew must come from the board layout or the
SoC's input timing **(unverified; schematic not read)**. Do not "fix" it by enabling one of the
delays unless RX CRC errors appear (RDES0 bit 1 with a good link). The ALDPS caveat in Linux
(RXC stops for tens to hundreds of milliseconds while the link is down) matters for the DMA
software reset; ALDPS's power-on default is **(unverified)**.

## A.11 What U-Boot leaves (boot log `Net:   eth0: ethernet@ff3f0000`)

`eth_initialize` probes every Ethernet device at start-up (that is when the `Net:` line is
printed) and calls `eth_write_hwaddr`. The network itself is only started by a network command or
a network boot target; with the system booting from SD (`mmc0` first in `boot_targets`), it was
most likely never started **(inference)**. State at kernel entry:

| Item | State | Why |
|---|---|---|
| ETH memory power domain | **on** (HHI_MEM_PD_REG0 bits 3:2 = 0) | U-Boot's driver model powers a device's `power-domains` before probe; `meson-ee-pwrc.c` has `PWRC_SM1_ETH_ID` = `MEM_PD("ETH", ...)` |
| Pins | GPIOZ_0..13 on function 1 (`pinctrl-0` default state applied at probe) | driver model |
| Clocks | `designware_eth_probe` enables all four `clocks` entries: CLKID_ETH (MPEG1 bit 3), FCLK_DIV2, MPLL2, FCLK_DIV2. The mux's `pclk` (MPEG0 bit 4) is not enabled by U-Boot's mux driver **(state unverified)** | `designware.c`, `mdio_mux_meson_g12a.c` |
| PRG_ETH0 | 0x1601 OR-ed into its previous value; PRG_ETH1 untouched | `dwmac_setup_axg` |
| MDIO mux | ETH_PHY_CNTL2 = 0 (external) after the first PHY access; ePHY PLL running | `mdio_mux_meson_g12a_select`, probe |
| PHY | reset pulsed (10 ms low, 1 s wait), then `rtl8211f_config` (BMCR reset, TX delay on, RX delay off, LED 0x617F, autonegotiation restarted). Out of reset, autonegotiating on its own; page register = 0 | `dm_mdio_reset`, `dw_phy_init` -> `phy_config` |
| MAC | **MAC address 0 programmed** (0x40/0x44, by `designware_eth_write_hwaddr`); no DMA reset, no descriptors, DMA and MAC RX/TX stopped (reset values) unless a network command ran | `eth_initialize` |
| If the network was used | DMA was reset and ran with U-Boot's chain rings in U-Boot memory; `_dw_eth_halt` cleared RE/TE and SR/ST afterwards; PHY page left at 0xA43 | `designware.c`, `realtek.c` |
| Before the jump | Ethernet is not removed by `bootm` (`dm_remove_devices_active` only removes devices flagged `DM_FLAG_ACTIVE_DMA` / `DM_FLAG_OS_PREPARE`; the designware driver has neither) | `boot/bootm.c` |

**MAC address**: `misc_init_r` (board `u200`, used for the BPI-M5) calls
`meson_generate_serial_ethaddr`: from the SoC serial (secure monitor), byte 0 = (crc16 >> 8) &
0xFC | 0x02 (locally administered, unicast), byte 1 = crc16 & 0xFF, bytes 2..5 = crc32 (forced
non-zero), stored in the environment variable `ethaddr` (only if not already set **(the "only if
unset" part is in `eth_env_set_enetaddr` semantics, unverified)**). `fdt_fixup_ethernet` then walks
`/aliases`: for `ethernet0` (= `/soc/ethernet@ff3f0000`) it writes **`local-mac-address`** (6
bytes, property created) and updates `mac-address` only if that property already exists (it does
not in this tree). So the kernel reads `local-mac-address` from the `ethmac` node; failing that,
the MAC address 0 registers (U-Boot programmed them), but a DMA software reset clears those, so
read them before the reset.

## A.12 DMA and caches

- No `dma-coherent` on `ethmac` (or anywhere in `meson-g12-common.dtsi` / `meson-sm1.dtsi`), no
  `dma-ranges`: the GMAC is **not coherent**; bus address = physical address. Descriptor list and
  buffer address registers are 32 bits (Linux writes `lower_32_bits`); RAM ends below
  0xF500_0000, so every buffer is reachable.
- Descriptors: Linux allocates them with `dma_alloc_coherent` (non-cacheable on this SoC);
  U-Boot keeps them cacheable and does explicit cache maintenance with each descriptor padded to
  64 bytes. Either put rings in Normal Non-Cacheable memory (simplest, contiguous 16-byte ring) or
  give each descriptor its own 64-byte line (chain mode).
- Alignment: descriptors at least 16-byte aligned (Linux: page-aligned allocation); buffers
  64-byte aligned is what U-Boot uses (`ARCH_DMA_MINALIGN`). The core's minimum buffer alignment
  is **(unverified)**; 64 bytes avoids the question and cache-line sharing.
- Maintenance: TX: clean (DC CVAC) the buffer, write TDES1/TDES2, then TDES0 with OWN, clean the
  descriptor, DSB, then write 0x1004. RX: invalidate the descriptor before reading RDES0, invalidate
  the buffer after OWN = 0 (and before giving it to the DMA, so no dirty line is written back over
  DMA data, as U-Boot does at `rx_descs_init`), set OWN, clean the descriptor, DSB.
- AXI burst settings (0x1028) and Bus Mode FB/AAL: left at reset/Linux values; no snoop/cache
  attributes are programmable in this integration **(inference: no such property or register is
  used by Linux)**.

## A.13 Ethernet checklist

| # | Step | Register / action | Check |
|---|---|---|---|
| 1 | ETH memory power on | 20 us; 0xFF63_C100 clr b3:2; 20 us | [ ] |
| 2 | Gates | 0xFF63_C144 set b3; 0xFF63_C140 set b4; 0xFF63_C2A4 b24 reads 1 | [ ] |
| 3 | Glue | 0xFF63_4540 = 0x0000_1601; 0xFF63_4544 b19:16 = 0 | [ ] |
| 4 | MDIO mux external | 0xFF64_C088 = 0 | [ ] |
| 5 | Pins | 0xFF63_46D8 = 0x1111_1111; 0xFF63_46DC b23:0 = 0x111111, b31:24 = 0; 0xFF63_4754 b27:0 all 1; 0xFF63_4530 clr b13:0; 0xFF63_4470 set b14 | [ ] |
| 6 | PHY reset | Z_15: out 0, dir output, 10 ms; release; 1 s | [ ] |
| 7 | PHY ID | MDIO PHY 0 reg 2 = 0x001C, reg 3 = 0xC916 (CR = 4) | [ ] |
| 8 | PHY config | reg 31 = 0; page 0xD8A reg 0x10 = 0; page 0xD08 reg 0x11 set b8, reg 0x15 clr b3; page 0; ANAR/GBCR; BMCR AN restart | [ ] |
| 9 | Link | BMSR b2 (second read) = 1; PHYSR 0x1A b5:4, b3 | [ ] |
| 10 | Descriptor type | 0x1058 b24 = 0 (normal); version 0x20 = 0x..37 | [ ] |
| 11 | DMA reset | 0x1000 set b0; poll b0 = 0 within 200 ms | [ ] |
| 12 | Bus mode, IRQs | 0x1000 = 0x0190_0800 (or 0x0001_C800); 0x101C = 0 | [ ] |
| 13 | Rings | RX OWN = 1, RBS1, RER/RCH; TX OWN = 0, TER/TCH; 0x100C, 0x1010 | [ ] |
| 14 | MAC address | 0x40 / 0x44 from `local-mac-address` | [ ] |
| 15 | MAC masks | 0x3C = 0x20F; 0x10C, 0x110, 0x200 = 0xFFFF_FFFF; 0x04 = 0 | [ ] |
| 16 | MAC config | 0x00 = 0x0061_0800 (1000 full) | [ ] |
| 17 | Start DMA | 0x1018 = 0x0220_0004, then set b1, then b13 | [ ] |
| 18 | Enable MAC | 0x00 set b2, b3 | [ ] |
| 19 | First frame | send a broadcast ARP; DMA Status TI/TU; TDES0 OWN cleared, ES = 0 | [ ] |
| 20 | First reception | RDES0 OWN = 0, FS = LS = 1, ES = 0; 0x1020 missed counter stays 0 | [ ] |

## A.14 Most likely causes on this SoC

"Link comes up but no packet is ever received":

1. **PS left at 1 at gigabit.** `GMAC_CORE_INIT` sets PS; gigabit needs PS = FES = 0. Also the
   other way round at 100 Mbit/s (PS = FES = 1). Re-read PHYSR after every link change.
2. **MAC address lost by the DMA software reset.** U-Boot's registers are cleared by the reset;
   without address 0 the perfect filter drops all unicast (broadcast ARP requests still arrive,
   replies to us never do). Rewrite 0x40/0x44 after the reset; set Frame Filter PR (bit 0) or RA
   (bit 31) to test.
3. **Descriptors not visible to the DMA**: cacheable descriptors without clean/invalidate (no
   `dma-coherent`); RBS1 = 0; OWN set before the other words are written; ring without RER (DMA
   walks past the end) or chain without RCH/next pointer; list address written after SR.
4. **RE or SR not set**, or RX DMA suspended (Status RU, RS = 4) and never resumed: write 0x1008
   after returning descriptors.
5. **PRG_ETH0 bits 2:0 not 1** (RMII or GMII selected) or bit 12 clear; RX data lands on the wrong
   interface logic.
6. **Wrong RGMII RX timing**: enabling the PHY RX delay (page 0xD08 reg 0x15 bit 3) or PRG_ETH1
   RX delay without need, or PRG_ETH0 ADJ bits left by someone else: every frame has CE (RDES0 bit
   1) and ES set, or is dropped in the MAC (missed counter 0x1020 rises).
7. **MDIO went to the internal PHY**: ETH_PHY_CNTL2 left non-zero (bits 5, 6, 9) makes the RX
   clock come from the internal PHY (bit 9 RX_CLK_EPHY); the external PHY links but the MAC hears
   nothing.
8. **RX pins Z_2..Z_7 not muxed** (the RX group is split: Z_2..Z_5 in `eth_pins`, Z_6/Z_7 in
   `eth_rgmii_pins`).

"Nothing is ever transmitted":

1. **TX clock generator off or wrong**: PRG_ETH0 bit 10 or 12 clear, bits 9:7 not 4, bit 4 set
   (MPLL2 source not configured). Without the 125 MHz clock nothing leaves the MAC, and the
   DMA software reset may still complete because it needs the RX clock, not the TX clock.
2. **TX delay doubled or missing**: PRG_ETH0 bits 6:5 must be 0 because the PHY adds 2 ns (page
   0xD08 reg 0x11 bit 8 = 1). Both set = 4 ns; both clear = 0 ns; either way the PHY receives
   garbage (link up, peer counts CRC errors).
3. **Enhanced descriptor layout used** (FS/LS/IC in TDES0 bits 28..30 instead of TDES1 bits
   29..31): the DMA sees a buffer size of 0 and no first/last segment.
4. **OWN, poll demand, ST or TE missing**: TDES0 bit 31 set last after the cache clean; 0x1004
   written; CSR6 bit 13; MAC bit 3.
5. **Checksum insertion (CIC) without TX store-and-forward**: COE needs TSF (Linux comment
   "Transmit COE type 2 cannot be done in cut-through mode"). Use CIC = 0 or set TSF.
6. **TX pins Z_8..Z_13 not muxed** (`eth_rgmii_pins` holds TX_CLK and TXD2/3) or PHY still in
   reset / power-down / isolate (BMCR bits 11, 10).
7. **Fatal bus error** (Status FBI bit 13): a descriptor or buffer address outside RAM or in the
   `no-map` firmware region; the DMA stops until the next software reset.

# Part B: SD and eMMC (`meson-gx-mmc`, v3 layout)

## B.1 Device tree recap

| | `sd_emmc_b` (microSD, U-Boot mmc 0) | `sd_emmc_c` (eMMC) |
|---|---|---|
| Node | `/soc/mmc@ffe05000` | `/soc/mmc@ffe07000` |
| `compatible` | Linux DT `"amlogic,meson-axg-mmc"` (v3 data: `meson_axg_data`); U-Boot's DT replaces it with `"amlogic,meson-sm1-mmc"` only (which Linux does not match) | same |
| `reg` / IRQ | 0xFFE0_5000 / 0x800; SPI 190 level high (INTID 222) | 0xFFE0_7000 / 0x800; SPI 191 (INTID 223) |
| `clocks` | `core` CLKID_SD_EMMC_B (HHI_GCLK_MPEG0 bit 25); `clkin0` CLKID_SD_EMMC_B_CLK0 (`assigned-clock-rates = <24000000>`); `clkin1` CLKID_FCLK_DIV2 (1 GHz) | `core` CLKID_SD_EMMC_C (MPEG0 bit 26); `clkin0` CLKID_SD_EMMC_C_CLK0 (24 MHz); `clkin1` FCLK_DIV2 |
| `resets` | RESET_SD_EMMC_B (45) | RESET_SD_EMMC_C (46) |
| Board | `bus-width = <4>`, `cap-sd-highspeed`, **`max-frequency = <35000000>` with the comment "Boot failures are observed at 50MHz"**, `disable-wp`, `cd-gpios = <&gpio GPIOC_6 GPIO_ACTIVE_LOW>`, `vmmc-supply = <&tflash_vdd>`, `vqmmc-supply = <&vddio_c>` | `bus-width = <8>`, `cap-mmc-highspeed`, `mmc-ddr-1_8v`, `mmc-hs200-1_8v`, `max-frequency = <200000000>`, `disable-wp`, `mmc-pwrseq = <&emmc_pwrseq>`, `vmmc-supply = <&vddao_3v3>`, `vqmmc-supply = <&emmc_1v8>` |
| Pins | `pinctrl-0 = <&sdcard_c_pins>`, `pinctrl-1 = <&sdcard_clk_gate_c_pins>`, names `"default", "clk-gate"` | `pinctrl-0 = <&emmc_ctrl_pins>, <&emmc_data_8b_pins>, <&emmc_ds_pins>`, `pinctrl-1 = <&emmc_clk_gate_pins>` |
| `dma-coherent` | absent (non-coherent) | absent |

Regulators (`meson-sm1-bananapi.dtsi`): `tflash_vdd` = fixed 3.3 V, `gpio = <&gpio GPIOH_8
GPIO_OPEN_DRAIN>`, enable-active-high, **always-on**; `vddio_c` = `regulator-gpio` 1.8/3.3 V,
`enable-gpios = <&gpio_ao GPIOE_2 GPIO_OPEN_DRAIN>` active high, `gpios = <&gpio_ao GPIOAO_6
GPIO_OPEN_DRAIN>`, `gpios-states = <1>`, `states = <1800000 0>, <3300000 1>` (**GPIOAO_6 = 1
selects 3.3 V**), always-on; `emmc_1v8` fixed 1.8 V always-on; `vddao_3v3` fixed always-on.
Line names: GPIOAO_6 "TF_3V3N_1V8_EN", GPIOE_2 "TF_PWR_EN", GPIOH_8 "TFLASH_VDD_EN", GPIOC_6
"CARD_EN_DET". `emmc_pwrseq`: `compatible = "mmc-pwrseq-emmc"`, `reset-gpios = <&gpio BOOT_12
GPIO_ACTIVE_LOW>`.

## B.2 Controller registers (offsets from the controller base; Linux `meson-gx-mmc.c`, U-Boot `meson_gx_mmc.h`)

**0x00 CLOCK**

| Bits | Field | Meaning |
|---|---|---|
| 5:0 | DIV | divider, **value = divisor** (`CLK_DIVIDER_ONE_BASED`); 1..63. 0 = clock off **(inference from ONE_BASED; unverified)** |
| 7:6 | SRC | 0 = `clkin0` (24 MHz crystal path, through HHI clk0), 1 = `clkin1` (fclk_div2, 1 GHz) |
| 9:8 | CORE_PHASE | 0 = 0°, 1 = 90°, 2 = 180°, 3 = 270°. Linux 2 (180°). U-Boot 3 (270°) for `meson-sm1-mmc` ("SM1 SoCs doesn't work fine over 50MHz with CLK_CO_PHASE_180 ... CLK_CO_PHASE_270 ... more stable"), 2 otherwise |
| 11:10 | TX_PHASE | Linux and U-Boot 0 |
| 13:12 | RX_PHASE | Linux 0; U-Boot does not set (0) |
| 21:16 | TX_DELAY (v3) | 0 |
| 27:22 | RX_DELAY (v3) | 0 |
| 28 | ALWAYS_ON (v3; v2 has it at bit 24) | Linux sets it in `meson_mmc_clk_init`; U-Boot does not (its `CLK_ALWAYS_ON` constant is the v2 bit 24 and is unused). Exact effect **(unverified)** |
| 29 | IRQ_SDIO_SLEEP (v3) | SDIO only; 0 |

**0x04 DELAY1, 0x08 DELAY2** (v3): per-line delay registers; **never written by Linux or U-Boot**;
field layout and reset values **(unverified)**. Leave alone.

**0x0C ADJUST** (v3; 0x08 on v2): bit 13 ADJ_EN (resampling enable), bit 15 DS_EN (data strobe),
bits 21:16 ADJ_DELAY. Linux clears ADJ_EN for legacy, SD HS, MMC HS and DDR52 timings
(`meson_mmc_check_resampling`) and uses it only for tuning (HS200/SDR104). Write ADJ_EN = 0.

**0x10 CALOUT**: calibration output, read-only, unused by both drivers **(unverified)**.

**0x40 START** (descriptor chain mode): bit 0 = 0 for a chain in DRAM (Linux never sets it; named
`START_DESC_INIT`; meaning "descriptors in internal SRAM" **(unverified)**), bit 1 DESC_BUSY
(write 1 with the address to start the chain; clear to stop), bits 31:2 descriptor address
(4-byte aligned). Linux writes **0 before every request** ("Stop execution") and at probe.

**0x44 CFG**

| Bits | Field | Notes |
|---|---|---|
| 1:0 | BUS_WIDTH | 0 = 1-bit, 1 = 4-bit, 2 = 8-bit |
| 2 | DDR | DDR modes only (clock doubled internally by Linux) |
| 7:4 | BLK_LEN | log2 of the block length (9 = 512). Max block 512 bytes (U-Boot rejects > 512) |
| 11:8 | RESP_TIMEOUT | log2 of the response timeout in clock cycles: 8 = 256 cycles (both drivers) |
| 15:12 | RC_CC | log2 of the command-to-command gap in cycles: 4 = 16 cycles (both drivers) |
| 18 | CLK_ALWAYS_ON (SD clock always on) | U-Boot clears it; Linux leaves 0 |
| 20 | CHK_DS | data strobe check (HS400); 0 |
| 22 | STOP_CLOCK | 1 = SD clock stopped; Linux sets it while changing the rate, clears it afterwards |
| 23 | AUTO_CLK | 1 = clock only runs during commands; **U-Boot sets it, Linux leaves 0** |
| 27 | ERR_ABORT | abort the chain on read/write errors; Linux sets it, U-Boot does not |

Linux's `meson_mmc_cfg_init` writes CFG = RESP_TIMEOUT 8 | RC_CC 4 | BLK_LEN 9 | ERR_ABORT =
**0x0800_4890 (computed)** (1-bit width); the bus width is changed later by RMW. U-Boot does RMW:
clears bit 18, sets bit 23 at probe; on every `set_ios`: width, BLK_LEN 9, RESP_TIMEOUT 8, RC_CC 4;
and before each data command BLK_LEN = log2(block size).

**0x48 STATUS** (also the interrupt status; bits 15:0 write-1-to-clear)

| Bit | Name | Meaning |
|---|---|---|
| 7:0 | RXD_ERR | read data CRC error, one bit per data line |
| 8 | TXD_ERR | write CRC status error |
| 9 | DESC_ERR | descriptor error |
| 10 | RESP_ERR | response CRC error |
| 11 | RESP_TIMEOUT | no response within CFG.RESP_TIMEOUT |
| 12 | DESC_TIMEOUT | command/data timeout from CMD_CFG.TIMEOUT |
| 13 | END_OF_CHAIN | **completion** (last descriptor, the one with END_OF_CHAIN, done) |
| 14 | RESP_STATUS | response status (Linux treats it as completion as well) |
| 15 | SDIO | SDIO card interrupt |
| 23:16 | DATI | data line levels (bit 16 = DAT0: 0 = card busy, `meson_mmc_card_busy`) |
| 30 | DESC_BUSY | descriptor engine busy |
| 31 | BUSY | controller busy |

U-Boot's masks: `STATUS_MASK` = 0xFFFF (write to clear), `STATUS_ERR_MASK` = bits 12:0.

**0x4C IRQ_EN**: same bit positions as STATUS 15:0. Linux enables 0x3FFF (`IRQ_EN_MASK`: CRC
errors 10:0, timeouts 12:11, END_OF_CHAIN 13); U-Boot writes 0 (polled).

**0x50 CMD_CFG, 0x54 CMD_ARG, 0x58 CMD_DAT, 0x5C CMD_RSP** (= the descriptor words; the
register set is "descriptor 0" for register mode):

| CMD_CFG bits | Field |
|---|---|
| 8:0 | LENGTH: number of blocks (BLOCK_MODE = 1) or number of bytes (BLOCK_MODE = 0). Max 511 (Linux `max_blk_count` = 511, U-Boot `b_max` = 511) |
| 9 | BLOCK_MODE |
| 10 | R1B: wait for busy on DAT0 after the response |
| 11 | END_OF_CHAIN: last descriptor (both drivers always set it in register mode) |
| 15:12 | TIMEOUT: log2 of the timeout in ms (10 = 1024 ms, 12 = 4096 ms, max 15 = 32768 ms) |
| 16 | NO_RESP |
| 17 | NO_CMD (data-only descriptor, chain continuation) |
| 18 | DATA_IO (command has a data phase) |
| 19 | DATA_WR (1 = write to card) |
| 20 | RESP_NOCRC (do not check the response CRC: R3) |
| 21 | RESP_128 (136-bit response: R2) |
| 22 | RESP_NUM (Linux sets it for every command with a response; U-Boot never does; meaning **(unverified)**) |
| 23 | DATA_NUM |
| 29:24 | CMD_INDEX |
| 30 | ERROR (written by the controller) |
| 31 | OWNER (1 = descriptor valid / owned by the controller; both drivers set it) |

CMD_DAT: bits 31:2 buffer address (`CMD_DATA_MASK`), **bit 1 big-endian, bit 0 SRAM**: a buffer
address must be 4-byte aligned or its low bits become these flags. CMD_RSP (when used as a
descriptor word): bits 31:1 response address, bit 0 SRAM; in register mode Linux writes 0 to
0x5C before starting.

**0x5C, 0x60, 0x64, 0x68 CMD_RSP0..RSP3**: response registers (B.4).

**0x94 RXD / TXD**: defined by Linux, unused **(unverified)**.

**0x200..0x7FF internal SRAM** (`SD_EMMC_SRAM_DATA_BUF_OFF` 0x200, `SD_EMMC_SRAM_DATA_BUF_LEN`
1536 bytes): bounce buffer used only with `amlogic,dram-access-quirk` (the G12A SDIO controller,
not set on these nodes). Linux then puts the physical address controller base + 0x200 in CMD_DAT
and accesses the SRAM with 32-bit reads/writes only. Not needed for SD or eMMC here: both
controllers DMA straight to DRAM.

Reset values of all registers **(unverified)**.

## B.3 Clocking

Path: HHI clk0 (`sd_emmc_b_clk0` / `sd_emmc_c_clk0`) -> controller `clkin0`; fclk_div2 (1 GHz) ->
`clkin1`; controller mux (CLOCK bits 7:6) and divider (bits 5:0) -> SD clock.

HHI clk0 registers (Linux `g12a.c`; U-Boot only toggles the gates and does not implement set_rate
for them, "TOFIX"):

| Clock | Register | Mux | Divider | Gate |
|---|---|---|---|---|
| SD (B) clk0 | HHI_SD_EMMC_CLK_CNTL 0xFF63_C264 | bits 27:25 | bits 22:16 (value = divisor - 1) | bit 23 |
| eMMC (C) clk0 | HHI_NAND_CLK_CNTL 0xFF63_C25C | bits 11:9 | bits 6:0 | bit 7 |
| (A, SDIO) clk0 | HHI_SD_EMMC_CLK_CNTL | bits 11:9 | bits 6:0 | bit 7 |

Mux parents: 0 = xtal (24 MHz), 1 = fclk_div2, 2 = fclk_div3, 3 = fclk_div5, 4 = fclk_div7. For
the assigned 24 MHz: **mux 0, divider field 0, gate 1** (SD: RMW 0xFF63_C264 bits 27:25 = 0, bits
22:16 = 0, bit 23 = 1; eMMC: RMW 0xFF63_C25C bits 11:9 = 0, bits 6:0 = 0, bit 7 = 1)
(computed). U-Boot assumes clkin0 = 24 MHz without programming the mux/divider; what BL2 leaves
there is **(unverified)**.

Controller clock values (Linux framework: mux picks the parent that gets closest, divider rounds
the rate down = divisor rounded up). Linux words include ALWAYS_ON (bit 28) and core phase 180°;
U-Boot words have no bit 28 and core phase 270° (SM1 compatible):

| Target | Source | Divisor | Actual | CLOCK (Linux style) | CLOCK (U-Boot SM1 style) |
|---|---|---|---|---|---|
| 400 kHz (identification) | clkin0 24 MHz | 60 | 400.0 kHz | **0x1000_023C** | 0x0000_033C |
| U-Boot `f_min` | clkin0 | 63 | 380.95 kHz | - | 0x0000_033F |
| 25 MHz (default speed) | clkin1 1 GHz | 40 | 25.0 MHz | **0x1000_0268** | 0x0000_0368 |
| 35 MHz (board `max-frequency`) | clkin1 | 29 | 34.48 MHz | 0x1000_025D | 0x0000_035D |
| 40 MHz (U-Boot `f_max`) | clkin1 | 25 | 40.0 MHz | 0x1000_0259 | 0x0000_0359 |
| 50 MHz (SD high speed, eMMC HS52 rounded down) | clkin1 | 20 | 50.0 MHz | 0x1000_0254 | 0x0000_0354 |

(All values computed.) U-Boot picks the source by rate: > 16 MHz uses 1 GHz, otherwise 24 MHz;
divisor = DIV_ROUND_UP(source, rate).

While the clock changes (`meson_mmc_clk_set`): Linux switches the CLK pin to its `clk-gate` pin
state (GPIOC_4 as GPIO with pull-down; eMMC BOOT_8), sets CFG.STOP_CLOCK (bit 22), sets/clears
CFG.DDR, writes the new divider/source, restores the pin to the SD function and clears
STOP_CLOCK. No command may be in flight. U-Boot simply writes the CLOCK register between commands
(with AUTO_CLK set the clock is idle then **(inference)**). A RustPi driver can follow U-Boot:
change CLOCK only when STATUS bit 31 (BUSY) is 0, or bracket the write with STOP_CLOCK set/clear.

Board limit: **35 MHz** for the SD slot per the DT comment; U-Boot ignores `max-frequency` (the
meson driver hard-codes `f_max` = 40 MHz and never parses the DT limits **(inference: no
`mmc_of_parse` call)**), so it ran the card at 40 MHz in high-speed mode. A conservative driver
uses 25 MHz default speed (no CMD6) first, then optionally high speed capped at 35 MHz
(0x1000_025D / 0x0000_035D).

## B.4 Sending a command

**Register mode (both drivers' single-command path; U-Boot uses only this)**, in order:

1. (Linux) START (0x40) = 0.
2. Clear STATUS: write 0xFFFF (U-Boot writes it after each command; do it before as well).
3. For data commands: CFG.BLK_LEN (bits 7:4) = log2(block size) (U-Boot: per command; Linux
   `meson_mmc_set_blksz` for multi-block).
4. CMD_CFG (0x50) = descriptor word 0 (table below).
5. CMD_DAT (0x58) = buffer physical address (4-byte aligned; 0 for no data).
6. (Linux) CMD_RSP (0x5C) = 0; write barrier.
7. **CMD_ARG (0x54) = argument: this write starts the command** (both drivers write it last;
   Linux: "ensure descriptor is written before kicked"). Note: `bpi-m5-port.md` section 4 says
   writing CMD_RSP starts it; the drivers do not support that reading.
8. Poll STATUS until bit 13 (END_OF_CHAIN) is set (U-Boot: up to 10 s), or wait for the
   interrupt (IRQ_EN bit 13 and the error bits).
9. Result: bit 13 never set -> timeout; bit 11 (RESP_TIMEOUT) -> no card / no response; bit 12
   (DESC_TIMEOUT) -> data or busy timeout; bits 10:0 -> CRC errors (Linux: any of 10:0 = -EILSEQ;
   U-Boot: any of 12:0 other than 11 = -EIO).
10. Read the response (below), then write STATUS = 0xFFFF.

**CMD_CFG words** (OWNER | END_OF_CHAIN | index << 24 | response bits | timeout << 12 | data bits;
timeout 10 = 1024 ms for commands without data as Linux uses, 12 = 4096 ms for data as Linux and
U-Boot use; U-Boot uses 12 for everything; RESP_NUM omitted, U-Boot style; all computed):

| Command | Response | Flags | CMD_CFG |
|---|---|---|---|
| CMD0 GO_IDLE | none | NO_RESP | 0x8001_A800 |
| CMD8 SEND_IF_COND (arg 0x0000_01AA) | R7 48-bit | - | 0x8800_A800 |
| CMD55 APP_CMD (arg RCA << 16, 0 before CMD3) | R1 | - | 0xB700_A800 |
| ACMD41 SD_SEND_OP_COND | R3 (no CRC) | RESP_NOCRC | 0xA910_A800 |
| CMD1 SEND_OP_COND (eMMC) | R3 | RESP_NOCRC | 0x8110_A800 |
| CMD2 ALL_SEND_CID | R2 136-bit | RESP_128 | 0x8220_A800 |
| CMD9 SEND_CSD (arg RCA << 16) | R2 | RESP_128 | 0x8920_A800 |
| CMD3 SEND_RELATIVE_ADDR (SD) / SET_RELATIVE_ADDR (eMMC, arg RCA << 16) | R6 / R1 | - | 0x8300_A800 |
| CMD7 SELECT_CARD (arg RCA << 16) | R1b | R1B | 0x8700_AC00 |
| CMD13 SEND_STATUS (arg RCA << 16) | R1 | - | 0x8D00_A800 |
| ACMD6 SET_BUS_WIDTH (arg 2 = 4-bit, 0 = 1-bit) | R1 | - | 0x8600_A800 |
| CMD6 SWITCH (SD, arg 0x80FF_FFF1 set high speed; 0x00FF_FFF1 check) | R1 + 64 bytes read | DATA_IO, BLOCK_MODE, LENGTH 1, CFG.BLK_LEN = 6 | 0x8604_CA01 |
| ACMD51 SEND_SCR | R1 + 8 bytes | DATA_IO, BLOCK_MODE, 1 block, BLK_LEN = 3 | 0xB304_CA01 |
| CMD6 SWITCH (eMMC, arg 0x03 << 24 | index << 16 | value << 8) | R1b, no data | R1B | 0x8600_AC00 |
| CMD8 SEND_EXT_CSD (eMMC) | R1 + 512 bytes | DATA_IO, BLOCK_MODE, 1 block, BLK_LEN = 9 | 0x8804_CA01 |
| CMD16 SET_BLOCKLEN (arg 512; SDSC only) | R1 | - | 0x9000_A800 |
| CMD17 READ_SINGLE_BLOCK | R1 + 512 bytes | DATA_IO, BLOCK_MODE, LENGTH 1 | 0x9104_CA01 |
| CMD18 READ_MULTIPLE_BLOCK (n <= 511 blocks) | R1 + n x 512 | DATA_IO, BLOCK_MODE, LENGTH n | 0x9204_CA00 + n |
| CMD12 STOP_TRANSMISSION | R1b | R1B | 0x8C00_AC00 |
| CMD24 WRITE_BLOCK | R1 + 512 bytes out | DATA_IO, DATA_WR, BLOCK_MODE, LENGTH 1 | 0x980C_CA01 |
| CMD25 WRITE_MULTIPLE_BLOCK | R1 + n x 512 out | DATA_IO, DATA_WR, BLOCK_MODE, LENGTH n | 0x990C_CA00 + n |
| CMD23 SET_BLOCK_COUNT (before CMD18/25, if supported) | R1 | - | 0x9700_A800 |

Linux encodes a single-block transfer in byte mode (BLOCK_MODE = 0, LENGTH = block size), which
for 512 bytes is a LENGTH field of 0 after masking; U-Boot always uses block mode with LENGTH =
block count. Use U-Boot's form.

R1b: with CMD_CFG.R1B the controller waits for DAT0 to be released before signalling
END_OF_CHAIN, within the TIMEOUT field (Linux: the command's busy timeout rounded up to a power of
two, 1024..32768 ms). STATUS bits 23:16 (DAT0 = bit 16) show the line directly.

**Responses** (`meson_mmc_read_resp`, U-Boot `meson_mmc_read_response`): 48-bit responses: RSP0
(0x5C) = the 32-bit payload (card status, OCR, RCA in bits 31:16 for R6, echo for R7). 136-bit: the
128 bits of CID/CSD with **RSP3 (0x68) = bits 127:96, RSP2 = 95:64, RSP1 = 63:32, RSP0 = 31:0**;
both drivers copy them to resp[0..3] in that order without any shift, so bits 7:1 of RSP0 hold
CRC7 as in the standard CID/CSD layout (Linux's `UNSTUFF_BITS` decoding works on it unchanged)
**(inference)**.

**Data**: DMA from/to DRAM at the CMD_DAT address. Address limit: 32 bits (CMD_DAT is 32 bits;
RAM ends below 0xF500_0000). Alignment: 4 bytes minimum for register mode (bits 1:0 are flags);
Linux requires 8-byte aligned segments for chain mode (`sg->offset % 8`); use 64 bytes (cache
lines). U-Boot passes its buffer directly; Linux register mode goes through a coherent bounce
buffer, chain mode maps the caller's pages.

**Descriptor chain mode (Linux, multi-segment)**: an array of 16-byte descriptors {cmd_cfg,
cmd_arg, cmd_data, cmd_resp} in DRAM (Linux: one page, coherent). First descriptor carries the
command; following ones add NO_CMD (bit 17); the last has END_OF_CHAIN. All have OWNER,
DATA_IO, timeout, LENGTH = blocks of that segment. Start: barrier, then START = descriptor
address | bit 1 (DESC_BUSY). Not needed for a block driver that transfers one contiguous buffer
per command.

**Interrupts versus polling**: U-Boot polls STATUS bit 13 with IRQ_EN = 0. Linux enables 0x3FFF,
acknowledges by writing the set bits back to STATUS in the hard interrupt, reads the response
there and finishes in the threaded handler. Level-triggered SPI 190/191: clear STATUS before
returning.

**After an error** (`meson_mmc_irq`, `meson_mmc_wait_desc_stop`): clear START bit 1, poll STATUS
until bits 31 and 30 are both 0 (Linux gives it 5 ms, polling every 100 us), clear STATUS. For a
failed data command the card may still be in the data state: send CMD12 (Linux sends `mrq->stop`
after errors in multi-block transfers, `meson_mmc_get_next_command`) and CMD13 until the card is
back in the transfer state. U-Boot only clears STATUS and returns an error. Linux retries
commands at the core level (`MMC_CMD_RETRIES`).

## B.5 SD card initialisation (Linux `mmc_rescan_try_freq`, `mmc_power_up`, `mmc_sd_get_cid`, `mmc_sd_init_card`; U-Boot `mmc_get_op_cond`)

1. Power: `vmmc` (tflash_vdd) is always-on, so neither Linux nor U-Boot can power-cycle the card
   (U-Boot's `regulator_set_enable` refuses to disable an always-on regulator, `-EACCES`, which
   `regulator_set_enable_if_allowed` turns into success). Linux `mmc_power_up`: 1-bit, legacy
   timing, signal voltage 3.3 V, wait `power_delay_ms` (10 ms), clock = f_init, wait 10 ms again
   ("at least 74 clock sizes, or 1 ms").
2. Clock 400 kHz (Linux tries 400, 300, 200, 100 kHz in turn; U-Boot uses 381 kHz), bus width 1.
3. CMD0 (Linux waits 1 ms before and after, `mmc_go_idle`).
4. CMD8 with arg 0x1AA (bits 11:8 = 1 for 2.7..3.6 V when the OCR has bits 23:15, check pattern
   0xAA): response byte 0 must echo 0xAA; success means SD 2.0+, so set HCS (OCR bit 30) in
   ACMD41.
5. ACMD41 (CMD55 arg 0 + CMD41) with arg = host OCR voltage window | HCS (bit 30) (| XPC bit 28,
   | S18R bit 24 only for UHS: not here): repeat every **10 ms for up to 2 s**
   (`SD_APP_OP_COND_PERIOD_US`, `SD_APP_OP_COND_TIMEOUT_MS`) until response bit 31 (busy/ready) =
   1; response bit 30 (CCS) = 1 means SDHC/SDXC (block addressing), 0 = SDSC (byte addressing).
6. CMD2 (CID), CMD3 (new RCA in response bits 31:16), CMD9 (CSD), CMD7 select (R1b).
7. ACMD51 (SCR, 8 bytes), optionally CMD6 check/set high speed (64-byte status; byte 16 bits 3:0
   must read 1 after "set"), then raise the clock (25 MHz default, <= 35 MHz high speed on this
   board).
8. ACMD6 arg 2 (4-bit), then CFG.BUS_WIDTH = 1.
9. SDSC only: CMD16 512. Data commands: CMD17/18/24/25, address = block number (SDHC) or byte
   offset (SDSC); multi-block ends with CMD12 (or uses CMD23 first, which Linux does when the SCR
   says CMD23 is supported).

## B.6 Bus set-up, voltage, card detect, pins

- Width: CFG bits 1:0 (1-bit 0, 4-bit 1, 8-bit 2), changed only after the card has accepted
  ACMD6 (SD) or the EXT_CSD BUS_WIDTH switch (eMMC).
- High-speed timing: SD high speed = CMD6 group 1 function 1 then a faster clock; no controller
  bit besides the clock (Linux clears ADJUST.ADJ_EN for SD HS). Core phase: see B.2 (Linux 180°,
  U-Boot SM1 270°).
- Voltage: SD I/O voltage comes from `vddio_c`, selected by GPIOAO_6 (**1 = 3.3 V**, 0 = 1.8 V),
  enabled by GPIOE_2 (high), both open-drain. A driver that stays at 3.3 V and at most 50 MHz (no
  UHS, never sends CMD11) **never switches it**. U-Boot has no GPIO-regulator driver in the
  BPI-M5 defconfig (only `CONFIG_DM_REGULATOR_FIXED`), so it does not touch these pins either; the
  level the boot ROM/BL2 used (3.3 V, it read the card) stays **(inference)**. Registers if ever
  needed (AO bank): direction 0xFF80_0024 (GPIOAO_6 bit 6, GPIOE_2 bit 18; 0 = output), output
  0xFF80_0034 (same bits), input 0xFF80_0028.
- Card power: `tflash_vdd` enable GPIOH_8 (open-drain, high = on), always-on: output 0xFF63_4468
  bit 8, direction 0xFF63_4464 bit 8, mux 0xFF63_46F0 bits 3:0 (0 = GPIO) (computed from the bank
  H table in `bpi-m5-usb.md`). Leave it alone.
- **Card detect GPIOC_6, active low** (`cd-gpios = <&gpio GPIOC_6 GPIO_ACTIVE_LOW>`): read
  **0xFF63_4454 bit 6** (bank C input register, reg 5); **0 = card present**. Direction
  0xFF63_444C bit 6 must be 1 (input); mux 0xFF63_46E4 bits 27:24 = 0 (GPIO). The DT sets no bias
  on it; the board pull-up is **(unverified)**.

Bank C (SD) and BOOT (eMMC) pin registers (`pinctrl-meson-g12a.c`: bank C pull-enable reg 1, pull
reg 1, dir reg 3, out reg 4, in reg 5, drive reg 1, mux reg 9; bank BOOT pull-enable 0, pull 0,
dir 0, out 1, in 2, drive 0, mux reg 0; all functions here are function 1):

| Register | SD (bank C) | eMMC (bank BOOT) |
|---|---|---|
| Mux | 0xFF63_46E4: C_0..C_5 (D0..D3, CLK, CMD) nibbles = 1 -> bits 23:0 = 0x11_1111; C_6 bits 27:24 = 0 | 0xFF63_46C0 = 0x1111_1111 (BOOT_0..7 = D0..D7); 0xFF63_46C4: BOOT_8 (CLK) bits 3:0 = 1, BOOT_10 (CMD) bits 11:8 = 1, BOOT_12 (RST#) bits 19:16 = 0, BOOT_13 (DS) bits 23:20 = 1 |
| Pull enable / direction | 0xFF63_4524 / 0xFF63_44EC: C_0..C_3 and C_5 enable + up (`bias-pull-up`); C_4 (CLK) disabled (`bias-disable`) | 0xFF63_4520 / 0xFF63_44E8: BOOT_0..7 and BOOT_10 enable + up; BOOT_8 disabled; BOOT_13 enable + down (`bias-pull-down`) |
| Drive strength | 0xFF63_4744: C_0..C_5 code 3 (4 mA) -> bits 11:0 = 0xFFF | 0xFF63_4740: BOOT_0..8, 10, 13 code 3 |
| GPIO dir / out / in | 0xFF63_444C / 0xFF63_4450 / 0xFF63_4454 | 0xFF63_4440 / 0xFF63_4444 / 0xFF63_4448 |
| `clk-gate` state | GPIOC_4 as GPIO (mux nibble 0) with pull-down | BOOT_8 as GPIO with pull-down |

## B.7 What U-Boot leaves (it has just read the kernel from `mmc@ffe05000`, U-Boot mmc 0)

| Item | State | Source |
|---|---|---|
| Gates | MPEG0 bit 25 (SD) and the clk0 gate (0xFF63_C264 bit 23) enabled; also FCLK_DIV2 | `meson_mmc_probe` `clk_enable_bulk` of `core`, `clkin0`, `clkin1` |
| clk0 mux/divider | not programmed by U-Boot (no set_rate) | U-Boot `clk/meson/g12a.c` |
| Reset | never pulsed by U-Boot | `meson_gx_mmc.c` has no reset handling |
| Pins | default state of `pinctrl-0` (GPIOC_0..5 function 1, pulls, 4 mA) | driver model |
| IRQ_EN | 0 | probe |
| CFG | bit 18 = 0, **bit 23 AUTO_CLK = 1**, width **4-bit** (1), BLK_LEN as left by the last data command (9 after block reads), RESP_TIMEOUT 8, RC_CC 4, other bits as before | `meson_dm_mmc_set_ios`, probe |
| CLOCK | SM1 core phase 270°, source 1 GHz, divisor 25: **0x0000_0359 (40 MHz)** if high speed was selected, which U-Boot does when the card supports it (host caps include `MMC_MODE_HS`, f_max 40 MHz) **(computed/inference)** | `meson_mmc_config_clock` |
| STATUS | cleared (0xFFFF written after the last command) | `meson_dm_mmc_send_cmd` |
| Card | initialised by U-Boot: selected (**transfer state**, RCA assigned), 4-bit bus, high-speed timing if supported; idle after the last read (U-Boot sends CMD12 after multi-block reads) | U-Boot `mmc.c` |
| Before the jump | `bootm` removes devices flagged `DM_FLAG_OS_PREPARE`: the `mmc_blk` child; the MMC uclass `pre_remove` hook `mmc_deinit` only does something with UHS/HS200/HS400 support compiled in (not in this defconfig), so the controller and card stay as above **(inference)** | `boot/bootm.c`, `mmc-uclass.c`, `mmc.c` |
| eMMC controller | probed at start-up (all MMC controllers are): CLOCK = 0x0000_033F (381 kHz), IRQ_EN 0, AUTO_CLK; the eMMC card itself is only initialised if something accessed mmc 1 **(inference)** | `meson_mmc_probe` |

Can the kernel start again from CMD0? **Yes.** CMD0 is accepted in the transfer state and returns
the card to idle; this is exactly what U-Boot itself does after the boot ROM and BL2 have used the
card, because its "power cycle" is a no-op on the always-on `tflash_vdd` (B.5 step 1). Start at
400 kHz, 1-bit, then the full sequence. No power cycle is needed or possible; the signal voltage is
still 3.3 V. Whether an SD card leaves high-speed timing on CMD0 is **(unverified)**; it does not
matter at 400 kHz. Gates, pins and the 3.3 V supply are already right; the clk0 mux/divider, CFG
(AUTO_CLK, width) and CLOCK must be reprogrammed. Linux additionally pulses the controller reset
(`device_reset_optional`: RESET_SD_EMMC_B = write BIT(13) to 0xFFD0_1008) before programming; safe
to copy.

## B.8 eMMC (`mmc@ffe07000`, 8-bit, 1.8 V)

Differences for a conservative driver (Linux `mmc_init_card`, `mmc_ops.c`, `pwrseq_emmc.c`):

- Controller: same register map at 0xFFE0_7000; gate HHI_GCLK_MPEG0 **bit 26**; clk0 in
  HHI_NAND_CLK_CNTL (0xFF63_C25C: mux 11:9 = 0, divider 6:0 = 0, gate bit 7 = 1); reset 46
  (pulse BIT(14) to 0xFFD0_1008); IRQ SPI 191.
- Pins: B.6 (BOOT bank). DS (BOOT_13) is only used for HS400.
- Signalling: `vqmmc` = `emmc_1v8`, fixed 1.8 V, always-on: nothing to switch. `vmmc` =
  `vddao_3v3`, fixed.
- **Hardware reset (`emmc_pwrseq`, reset-gpios BOOT_12 active low)**: Linux requests the line
  "output low" in the logical sense = **electrical high (released)** at probe. Its reset pulse
  (`mmc_pwrseq_emmc_reset`, run by `mmc_hw_reset_for_init` before every card init): assert
  (electrical **low**) for **1 us**, release (high), wait **200 us**. Registers: BOOT_12 = bit 12:
  output 0xFF63_4444, direction 0xFF63_4440 (0 = output), mux 0xFF63_46C4 bits 19:16 = 0. The
  card honours RST_n only if its EXT_CSD RST_n_FUNCTION (byte 162) enables it **(eMMC standard,
  unverified for this part)**. U-Boot's defconfig has no `CONFIG_MMC_PWRSEQ`, so U-Boot does not
  drive BOOT_12 **(inference)**.
- Initialisation (Linux order): CMD0 (1 ms before and after), **CMD1** with arg = OCR | bit 30
  (sector addressing), every **4 ms for up to 1 s** (`MMC_OP_COND_PERIOD_US`,
  `MMC_OP_COND_TIMEOUT_MS`) until response bit 31 = 1; CMD2; **CMD3 with an RCA chosen by the
  host** (Linux uses 1; arg RCA << 16); CMD9; CMD7 (R1b); **CMD8 SEND_EXT_CSD** (512-byte read).
- Speed and width for "high speed at 52 MHz, 8-bit, no HS200, no DDR": CMD6 SWITCH (R1b, arg =
  3 << 24 | index << 16 | value << 8): **HS_TIMING (EXT_CSD 185) = 1**, wait busy, CMD13 and check
  status bit 7 (SWITCH_ERROR) = 0, raise the clock to 50 MHz (1 GHz / 20; 52 MHz is not reachable
  with an integer divisor of 1 GHz without exceeding it); **BUS_WIDTH (EXT_CSD 183) = 2** (8-bit
  SDR; 1 = 4-bit), CMD13, CFG.BUS_WIDTH = 2. Linux verifies the width with the bus test
  (CMD19/CMD14) or by re-reading EXT_CSD (`mmc_compare_ext_csds`); re-reading EXT_CSD in 8-bit
  mode and comparing is a cheap check.
- Do not set CFG.DDR, ADJUST, DS or anything HS200/HS400 related; Linux disables HS400 on this
  controller (`mmc->caps2 &= ~MMC_CAP2_HS400`) and needs tuning (ADJUST resampling) for HS200.
- Capacity: EXT_CSD SEC_COUNT (bytes 212..215) in 512-byte sectors (eMMC standard).
- State at hand-over: the boot ROM tries eMMC before SD (`bpi-m5-port.md` section 10), and U-Boot
  probed the controller; the card state is unknown. Always do the BOOT_12 reset pulse and the full
  sequence from CMD0.

## B.9 Linux versus U-Boot (the simple driver is the model)

| Aspect | Linux | U-Boot |
|---|---|---|
| Controller reset | pulse reset line at probe | none |
| clk0 (HHI) | set to 24 MHz (mux xtal, divider /1) via `assigned-clock-rates` | gate only |
| CLOCK | ALWAYS_ON (bit 28), core 180°, TX 0, RX 0; rate change with clk-gate pinmux + STOP_CLOCK | no bit 28, core 270° (SM1) / 180° (others), TX 0; direct write |
| CFG | fresh word 0x0800_4890 (ERR_ABORT, no AUTO_CLK) | RMW: AUTO_CLK = 1, bit 18 = 0 |
| Max clock | DT `max-frequency` (35 MHz SD, 200 MHz eMMC) | hard-coded 40 MHz |
| Modes | HS200 with resampling tuning, DDR52 | legacy / HS only |
| Command start | START = 0, CMD_CFG, CMD_DAT, CMD_RSP = 0, CMD_ARG | CMD_CFG, CMD_DAT, CMD_ARG |
| CMD_CFG extras | RESP_NUM (bit 22) for every response; byte mode for one block; timeout 1024 ms (no data) / data timeout rounded to 2^n ms | no RESP_NUM; always block mode; timeout 4096 ms |
| Multi-segment | descriptor chain in coherent DRAM via START | never |
| Data buffers | coherent bounce buffer (register mode) or mapped pages (chain mode) | caller's buffer; invalidate before reads, copy + clean for writes (a fresh `calloc`ed buffer per write) |
| Completion | interrupts 0x3FFF, threaded handler, CMD12/CMD23 | poll STATUS bit 13, 10 s timeout |
| Errors | stop descriptor engine, wait for idle, report, core retries | clear STATUS, return -ETIMEDOUT / -EIO |
| Card power | vmmc/vqmmc via regulators (always-on here) | vmmc fixed regulator (always-on), no vqmmc driver |
| eMMC reset | `mmc-pwrseq-emmc` pulse 1 us / 200 us | none (no `MMC_PWRSEQ`) |

Note U-Boot invalidates the read buffer only before the transfer. On ARMv8 the CPU may refill
cache lines speculatively during the DMA, so invalidate **after** the transfer as well (as Linux's
`dma_unmap` does) **(architectural; inference for this SoC)**.

## B.10 SD/eMMC checklist

| # | Step | Register / action | Check |
|---|---|---|---|
| 1 | Gate | 0xFF63_C140 set b25 (SD) / b26 (eMMC) | [ ] |
| 2 | clk0 24 MHz | SD: 0xFF63_C264 b27:25 = 0, b22:16 = 0, b23 = 1; eMMC: 0xFF63_C25C b11:9 = 0, b6:0 = 0, b7 = 1 | [ ] |
| 3 | Reset | write 0x2000 (SD) / 0x4000 (eMMC) to 0xFFD0_1008; 0xFFD0_1084 b13 / b14 read 1 | [ ] |
| 4 | Pins | B.6 mux, pulls, drive; CD pin input | [ ] |
| 5 | Card present | 0xFF63_4454 b6 = 0 | [ ] |
| 6 | Stop and quiesce | START = 0; IRQ_EN = 0; STATUS = 0xFFFF | [ ] |
| 7 | CFG | 0x0800_4890 (or U-Boot style with b23 = 1); width 1-bit | [ ] |
| 8 | ADJUST | 0x0C clr b13 | [ ] |
| 9 | 400 kHz | CLOCK = 0x1000_023C; wait >= 1 ms (Linux 10 ms) | [ ] |
| 10 | CMD0, CMD8 | 0x8001_A800; 0x8800_A800 arg 0x1AA, RSP0 = 0x1AA | [ ] |
| 11 | ACMD41 loop | 10 ms period, 2 s max, RESP_NOCRC; RSP0 b31 = 1; CCS = b30 | [ ] |
| 12 | CMD2, CMD3, CMD9, CMD7 | RCA from RSP0 b31:16; CMD7 with R1B | [ ] |
| 13 | 25 MHz | CLOCK = 0x1000_0268 | [ ] |
| 14 | 4-bit | ACMD6 arg 2; CFG b1:0 = 1 | [ ] |
| 15 | Read block 0 | CFG BLK_LEN 9; CMD17 0x9104_CA01; CMD_DAT 64-byte aligned buffer; invalidate after; MBR signature 0x55AA at 510 | [ ] |
| 16 | Multi-block | CMD18 + CMD12 (R1b); n <= 511 | [ ] |
| 17 | (eMMC) | BOOT_12 pulse; CMD1 loop; CMD3 RCA 1; EXT_CSD; HS_TIMING 1; 50 MHz; BUS_WIDTH 2; CFG width 2 | [ ] |

## B.11 Most likely causes on this controller

"Commands time out":

1. **Clocks**: MPEG0 bit 25/26 or the clk0 gate off, or clk0's mux/divider not giving 24 MHz
   (U-Boot never programs them), or CLOCK bits 5:0 = 0.
2. **CMD_ARG not written last**: writing CMD_CFG/CMD_DAT after CMD_ARG, or expecting a write to
   CMD_RSP to start the command. CMD_CFG without OWNER (bit 31) or END_OF_CHAIN (bit 11) never
   completes.
3. **Stale STATUS**: END_OF_CHAIN (bit 13) left set from the previous command makes the next one
   look finished at once (response read too early, then everything after it "times out"). Clear
   STATUS before starting and after reading.
4. **START left running** (bit 1) from a previous chain or from U-Boot's era: write START = 0
   first, as Linux does before every request.
5. **Pins / CLK gated**: GPIOC_0..5 not on function 1 (or GPIOC_4 left in the `clk-gate` GPIO
   state), CFG.STOP_CLOCK (bit 22) left set after a rate change, CMD line without pull-up.
6. **Response type wrong**: NO_RESP on a command that answers, RESP_128 missing for CMD2/CMD9,
   RESP_NOCRC missing for ACMD41/CMD1 (shows as RESP_ERR bit 10 rather than a timeout), ACMD41
   sent without the preceding CMD55.
7. **Card still busy**: no R1B on CMD7/CMD12/CMD6 (eMMC switch), so the next command hits a busy
   card; TIMEOUT field too short for writes.
8. **Bus width switched on the host before the card** (or ACMD6 failed): data commands time out or
   show CRC errors.

"Reads return corrupted data":

1. **Cache**: buffer not invalidated after the DMA (no `dma-coherent`), or not cache-line
   aligned so a neighbouring CPU write cleans a dirty line over DMA data.
2. **CFG.BLK_LEN** left at 6 (after CMD6) or 3 (after ACMD51): a "512-byte" read transfers 64 or
   8 bytes per block. U-Boot rewrites BLK_LEN before every data command; do the same.
3. **CMD_DAT low bits**: an address not 4-byte aligned sets bit 0 (data to internal SRAM) or bit 1
   (big-endian), giving zeros or byte-swapped words.
4. **Addressing**: byte offsets sent to an SDHC/SDXC card (CCS = 1 needs block numbers) or vice
   versa for SDSC.
5. **Clock above the board limit**: > 35 MHz on the SD slot (DT comment: failures at 50 MHz);
   check STATUS bits 7:0 (per-line read CRC). Stay at 25 MHz until reads are clean; the core phase
   (180° Linux, 270° U-Boot SM1) is the next knob.
6. **Single block in byte mode with LENGTH 512** (masked to 0); use block mode, LENGTH 1.
7. **Multi-block without CMD12**: the card keeps streaming; the next command's response and data
   are garbage.
8. **eMMC width/timing mismatch**: CFG 8-bit before BUS_WIDTH = 2 was accepted, or DDR bit set
   without DDR mode.

## Measured on a BPI-M2 Pro (2026-12-10, at the prompt of U-Boot 2024.07 from Armbian)

Read with `md.l`, `mii` and `mmc info`. Where these differ from the text above, these are right
for this board and boot chain.

### Ethernet

| What | Network never started | After `dhcp` (as after a TFTP boot) |
|---|---|---|
| PRG_ETH0 / PRG_ETH1 (0xFF63_4540) | 0x0000_1601 / 0 | same |
| ETH_PHY_CNTL0..2 (0xFF64_C080) | 0, 0, 0 (external bus) | same |
| HHI_MEM_PD_REG0 (0xFF63_C100) | 0xFFFC_00F3 (bits 3:2 clear) | |
| HHI_GCLK_MPEG0 / MPEG1 (0xFF63_C140) | 0xFFFF_FFFF both (every gate on) | |
| MAC Configuration (0x0000) | 0 | 0x0020_E800 (100 full, RE/TE off) |
| Version (0x0020) | 0x0000_1137 (core 3.7, user 0x11) | |
| MAC address 0 High / Low | bit 31 of the high word set, bytes 5 and 4 of the address in its low 16 bits, bytes 3..0 in the low word (U-Boot's `ethaddr`: a locally administered address made from the SoC's serial number) | same |
| DMA Bus Mode (0x1000) | 0x0002_0100 (reset value) | 0x0001_C800 |
| DMA RX / TX list (0x100C / 0x1010) | 0 | 0x7BF4_AD80 / 0x7BF4_A980 (U-Boot's memory) |
| DMA Status (0x1014) | 0 | 0x0400_0546 (stale bits) |
| DMA Operation Mode / Interrupt Enable | 0 / 0 | 0x0020_0000 / 0 |
| Hardware feature (0x1058) | **0x000D_4F37: bit 24 clear, normal descriptors** | |
| PHY page register (0x1F) | 0 | **0x0A43** |

- The RTL8211F answers at MDIO address **1** and at 0 (its broadcast address). ID 0x001C / 0xC916;
  register 15 = 0x2000.
- U-Boot's tree for `ethernet@ff3f0000`: `phy-mode = "rgmii-txid"`, `interrupts = <0 8 4>`,
  `snps,reset-gpio` GPIOZ_15 with `snps,reset-delays-us = <0 10000 1000000>` and
  `snps,reset-active-low`, FIFO depths 4096 / 2048, no `max-speed`.
- On this bench the link is **100 Mb/s full duplex**: BMSR 0x79AD, register 4 = 0x01E1, partner
  (5) = 0xC1E1, register 10 = 0x0800 (the partner offers 1000 full), status register 0x1A (page
  0xA43) = 0x301E, and register 9 reads 0. With 0x0200 written to register 9 and autonegotiation
  restarted, the link stayed down for more than 6 s and then came back at 100 Mb/s with register
  9 reading 0 again, nobody having written it: the PHY withdraws its gigabit advertisement by
  itself when gigabit cannot be established (a cable with two pairs, probably). A driver must
  wait that out and use the speed the status register reports.

- **The driver on the board** (`kernel/src/drivers/dwmac/`, booted over TFTP, so after U-Boot
  used the network): the tree's PHY node has address 0 (the RTL8211F's broadcast address; it
  works). The multiplexer's ETH_PLL_CTL0 reads 0x59C0_040A: the internal PHY's PLL is configured
  (by U-Boot's multiplexer driver; whether already before U-Boot used the network was not
  read) and is left as it is. GPIOZ_14 (the PHY's interrupt line) reads low. The hardware feature register reads 0x100D_4F37 once the glue is
  programmed (active PHY interface field 1, RGMII). After the reset on GPIOZ_15 (10 ms low, 1 s
  wait: the pad reads high when released as an input, so the board has a pull-up) the PHY
  identifies, TXCR reads 0x0109 and RXCR 0x0011 after set-up, the DMA software reset completes
  in 10 ms, and the DMA runs with bus mode 0x0190_0800, operation mode 0x0220_2006, interrupt
  enable 0x0001_A060. The link comes up 14 s later at 100 Mbit/s full duplex (PHYSR 0x301C,
  register 9 back at 0 by itself, register 10 = 0x0800), MAC configuration 0x0061_C80C. DHCP,
  DNS, NTP, HTTP and HTTPS work; 26 MiB received in 19062 frames without a drop, a CRC error or a
  TCP retransmission (a 13 MiB gzip file fetched twice and checked by its CRC-32); ping to the
  gateway 0.5 ms. With `rgmii-txid` the PHY adds the TX delay and nothing adds an RX delay: that
  is enough at 100 Mbit/s; gigabit is not proven.

### DHCP and the first seconds of a link (2026-12-10 afternoon, BPI-M2 Pro, a home router)

Seen with the `debug` boot argument (the DHCP client's `dhcp:` trace lines) and the driver's
link reports (`dwmac: at link-up:`, `5 s after link-up:`, `30 s after link-up:`: MAC, DMA,
MMC and glue registers, the driver's counters, the PHY's registers including EEE), over a
dozen boots; addresses are not recorded here.

- **A fresh link passes nothing for 4.5 to 7 s.** After the PHY reports the link (100 Mbit/s
  full duplex), the MAC receives no frame at all (MMC receive counter 0 at +5 s on a busy home
  network) and nothing sent gets an answer: pings to the gateway from the board and to the
  board from a PC on the same router both fail for that long, then none is lost (80 pings at
  0.2 s: the first 20 to 31 lost, all the rest answered in 0.5 ms). The same with
  `dwmac=fast` (10/100 only: link in 3 s instead of 14 s, no gigabit fall-back), so the
  fall-back is not the cause. U-Boot, which only advertises 10/100 on this bench, needs 5 to 8
  BOOTP broadcasts (about 10 s) after its own autonegotiation restart: the same window. It is
  on the far side or in the PHY, not in the MAC (whose counters show nothing arriving).
- **The router answers in one form**: limited broadcast (IP 255.255.255.255 to the Ethernet
  broadcast address) with the BROADCAST flag echoed (`flags 0x8000`), from its own address,
  server id = that address, no relay. An OFFER comes within 50 ms of the first DISCOVER sent
  after the window.
- **It ignores REQUESTs for about 2 s after its OFFER** (every boot: the REQUEST sent with the
  OFFER and the one a second later get nothing; the next, 1.9 to 2.4 s after the OFFER, is
  ACKed within 3 ms). Presumably it checks that the offered address is free first.
- So the lease comes 7.8 to 9.0 s after `net: link up` (six boots: 8.5, 7.8, 8.8, 8.3, 8.4,
  9.0), the window plus the router's 2 s; with the earlier client (1 s, 2 s, 4 s back-off) it
  was 10.4 to 10.7 s, and with RFC 2131's 4 s, 8 s back-off from link-up it was 17.9 s (one boot). An
  address within 3 s of link-up is not possible on this network. The client now retransmits
  every second (±250 ms) for the first 10 s after link-up, then RFC 2131's back-off.
- **A link flap** (`dwmac=flap`, autonegotiation restarted 10 s after link-up, with the lease
  bound): the link is down for 14 s (the PHY tries gigabit again and falls back again), the
  address stays configured meanwhile (`ifconfig`: DOWN, still `dhcp bound`), and at link-up the
  client confirms the lease by INIT-REBOOT: broadcast REQUESTs for the address, one a second;
  the first sent after the dead window (6.7 s after link-up) is ACKed within 3 ms, without the
  2 s the router takes after an OFFER. Keeping the lease across reboots (it is not stored)
  would let a boot do the same.
- **Transmit**: in these boots every frame sent after the window arrived (the earlier "DHCP
  stuck in `selecting` with RX rising and TX 6, then 8" and "pings 100 % lost" boots were not
  reproduced; one of them was a cable that was out). The link reports would show such a boot:
  TDES0 of failed transmissions is logged (`dwmac: transmit error in descriptor`), and the
  MAC, DMA and PHY state at link-up, +5 s and +30 s. Facts from them: the MMC **transmit**
  counters (0x118, 0x168 and the error counters) stay 0 even while frames demonstrably leave;
  the receive ones count. The partner advertises no EEE (MMD 7.61 = 0), so EEE is not in use
  although the RTL8211F advertises it (MMD 7.60 = 0x0006) and has PHY-mode EEE on (page 0xA43
  register 0x19 = 0x0863, bit 5). PRG_ETH0 0x1601, PRG_ETH1 0 at every link-up.
- Bench options (`dwmac=` takes a list): `fast` advertises 10/100 only, `slow` 10 only,
  `noeee` turns EEE off (advertisement and PHY-mode EEE), `flap` restarts autonegotiation once
  10 s after the first link-up (a link flap without touching the cable).

### SD and eMMC

| What | After U-Boot's probe | After U-Boot initialised the card |
|---|---|---|
| SD CLOCK (0xFFE0_5000) | 0x0000_033F | **0x0000_0354** (1 GHz / 20 = 50 MHz, core phase field 3) |
| SD CFG (0x44) | 0x0080_4791 | 0x0080_4891 (4-bit, block length 9, bit 23 set) |
| SD STATUS / IRQ_EN | 0x01FF_0000 / 0 | 0x01FF_0000 / 0 |
| eMMC CLOCK (0xFFE0_7000) | 0x0000_033F | 0x0000_0354 |
| eMMC CFG | 0x0080_4791 | 0x0080_4892 (8-bit) |
| HHI_SD_EMMC_CLK_CNTL (0xFF63_C264) | 0x0080_0000 (gate only) | |
| HHI_NAND_CLK_CNTL (0xFF63_C25C) | 0x0000_0080 (gate only) | |
| Card detect (0xFF63_4454), card in | 0x0000_002F (bit 6 clear) | |
| Reset register 0xFFD0_1008 | 0 | |

- U-Boot runs the SD slot at 50 MHz ("SD High Speed (50MHz)", 4-bit), not the 40 MHz computed in
  B.7. The card on the bench: manufacturer 0x02, OEM 0x544D, "SA16G", SD 3.0, 14.4 GiB.
- The M2 Pro's eMMC: manufacturer 0x15, "AJTD4R", MMC 5.1, 14.6 GiB, 8-bit high speed at 52 MHz
  in U-Boot, two 4 MiB boot areas (not write protected) and a 4 MiB RPMB.

- U-Boot's tree names both controllers `amlogic,meson-sm1-mmc` only (Linux's has
  `amlogic,meson-axg-mmc`); its `max-frequency` for the SD slot is 50 MHz.
- **After the reset pulse, CLOCK must be the first controller register written** (Linux's probe
  order: clock, configuration, then START and the interrupt registers). With START, IRQ_EN,
  STATUS and CFG written first and CLOCK last, the board hung without a word at that point:
  the pulse leaves CLOCK at its reset value, and a divider of 0 gives the controller no clock.
- With that order (`kernel/src/drivers/meson_mmc.rs`), read-only: the SD card answers CMD8,
  is ready after 2 ACMD41 (OCR 0xC0FF_8000), 30253056 blocks, SCR says SD 3.0 with CMD23, 4-bit
  at 25 MHz (CLOCK 0x1000_0268), ready 58 ms after the stage starts; the eMMC is ready after 2
  CMD1 (OCR 0xC0FF_8080), EXT_CSD revision 8, 30535680 sectors, card type 0x57, partition
  configuration 0x10, RST_n function 1, high-speed timing at 50 MHz (CLOCK 0x1000_0254) on an
  8-bit bus (checked by reading EXT_CSD again), ready in 63 ms. Both pass the read self-check
  (sector 0 twice, 32 blocks multi-block against single reads); the interrupt (INTID 222 / 223)
  arrives.
- Writing, on the card image's first boot (after U-Boot loaded the kernel from the card: CLOCK
  0x354, CFG 0x0080_4891 at hand-over): the data partition's entry was grown from 64 MiB to
  14640 MiB (sector 0 rewritten and read back) and the partition formatted and mounted as
  `/data` in 1.16 s. A 22-byte file, a 729144-byte copy of a program (same CRC as the original)
  and a 13244943-byte download (gzip's CRC-32 good) were written; after `sync` and a reset the
  card booted again (U-Boot reads the rewritten partition table), the partition was neither
  grown nor formatted again, and all three files read back with the same checksums.

### Loading a test kernel without touching the card

`reboot` in RustPi's serial shell resets the board (PSCI); a key during U-Boot's two-second
countdown stops it; then `setenv stdin serial` (the USB keyboard is an input too), `setenv
autoload no; dhcp; setenv serverip PC`, `tftpboot ${kernel_addr_r} Image`, `tftpboot
${ramdisk_addr_r} system.img`, `setenv bootargs ...`, `booti ${kernel_addr_r}
${ramdisk_addr_r}:${filesize} ${fdtcontroladdr}` (0x0808_0000, 0x1300_0000; the tree is at
0x7BF1_C540). This U-Boot has `tftpboot`, `pxe`, `loadb`/`loadx`/`loady` and `ums`, but no
`wget`, `tftpsrv` or `fastboot`: the PC must accept the TFTP request (inbound UDP 69).

A test kernel that hangs would need a hand on the power plug. The SoC's watchdog
(`amlogic,meson-gxbb-wdt`, 0xFFD0_F0D0) avoids that: before `booti`, `mw.l ffd0f0d8 MS` (the
timeout in milliseconds, at most 0xFFFF), `mw.l ffd0f0dc 0` (clear the counter), `mw.l ffd0f0d0
03245dc0` (24 MHz / 24000, reset enable, clock, enable). RustPi does not service it, so the board
resets MS later whatever the kernel does and then boots the card's own kernel. Seen: armed for
8 s at the U-Boot prompt, the board was back in U-Boot 11 s later. (The firmware leaves CTRL =
0x0160_5DBF and TCNT = 5000 after a PSCI reset.)

## Sources

Linux (raw.githubusercontent.com/torvalds/linux/master/...):
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m5.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m2-pro.dts
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12-common.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac-meson8b.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac1000_core.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac1000_dma.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac1000.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac_lib.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/dwmac_dma.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/enh_desc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/norm_desc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/descs.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/descs_com.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/ring_mode.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/chain_mode.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/stmmac_main.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/stmmac_mdio.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/stmmac_platform.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/hwif.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/common.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/mmc_core.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/mmc.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/ethernet/stmicro/stmmac/stmmac.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/linux/stmmac.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/mdio/mdio-mux-meson-g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/net/phy/realtek/realtek_main.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/clk/meson/g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pmdomain/amlogic/meson-ee-pwrc.c
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/power/meson-sm1-power.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/reset/amlogic,meson-g12a-reset.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/clock/g12a-clkc.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/gpio/meson-g12a-gpio.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/interrupt-controller/amlogic,meson-g12a-gpio-intc.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson-g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pinctrl/meson/pinctrl-meson-axg-pmx.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/host/meson-gx-mmc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/core.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/sd.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/sd_ops.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/mmc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/mmc_ops.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/mmc/core/pwrseq_emmc.c

U-Boot (raw.githubusercontent.com/u-boot/u-boot/master/...):
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/designware.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/designware.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/dwmac_meson8b.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/mdio_mux_meson_g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/phy/realtek.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/phy/phy.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/net/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/net/eth-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/net/mdio-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/net/mdio-mux-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/mmc/meson_gx_mmc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/mmc/meson_gx_mmc.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/mmc/mmc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/mmc/mmc-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/power/regulator/regulator-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/power/domain/meson-ee-pwrc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/clk/meson/g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/core/device-remove.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/include/asm/arch-meson/clock-g12a.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/include/asm/arch-meson/eth.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/board-common.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/board-g12a.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/Kconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/board/amlogic/u200/u200.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-sm1-bananapi-m5-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-sm1-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-g12-common-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/configs/bananapi-m5_defconfig
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/fdt_support.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/bootm.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/lib/bootm.c

Boot logs (descriptor type and core version on Amlogic hardware):
- https://github.com/home-assistant/operating-system/issues/1096 (Odroid-N2, G12B, `meson8b-dwmac ff3f0000.ethernet`: Synopsys ID 0x37, User ID 0x11, Normal descriptors, Ring mode)
- https://gist.github.com/hyphop/0e06b466b5caa25c5047278bdad93e2b (GXL board, `c9410000.ethernet`: same messages, RTL8211F)

## Not verified

- **Normal descriptors on SM1**: confirmed by Linux logs on G12B (same MAC at the same address)
  and GXL, and by U-Boot's driver configuration, not by a log from an S905X3. Read HW Feature
  0x1058 bit 24 on the board.
- Reset values of PRG_ETH0/1, the GMAC Bus Mode register after software reset (assumed only
  PBL/RPBL fields set), and all SD/eMMC controller registers.
- Whether the mux `pclk` (HHI_GCLK_MPEG0 bit 4) is on at hand-over (U-Boot does not enable it;
  Linux marks it `CLK_IGNORE_UNUSED`). Note U-Boot's own clock table maps CLKID_SD_EMMC_A to
  MPEG0 bit 4, where Linux has `eth_phy` (bit 24 is SD_EMMC_A in Linux).
- clk81 rate (expected 166.67 MHz) and therefore the exact MDC frequency; CR = 4 is right for
  150..250 MHz.
- Open-drain handling of GPIOZ_15 by U-Boot's meson GPIO driver and the presence of a board
  pull-up on ETH_NRST; same for GPIOC_6 (card detect) pull-up.
- RTL8211F datasheet facts: reset pulse minimum and post-reset delay, ALDPS power-on default,
  PHYSR bit 2 as real-time link (only U-Boot uses it), PHYSR bit 11 (Linux: master/slave; U-Boot
  names it "speed done" without using it), page 0 register 0x1A aliasing page 0xA43.
- Where the RGMII RX clock delay comes from on the BPI-M5/M2 Pro PCB (neither the PHY nor the MAC
  adds it in either software stack).
- DMA Interrupt Enable bit names beyond those Linux defines; TU being a "normal" interrupt;
  Missed Frame Counter clear-on-read; Frame Filter reset value accepting broadcast; MAC Interrupt
  Status bit 4; the minimum buffer alignment of the GMAC DMA; DSL units on this AXI integration.
- That U-Boot never started the network in the user's boot (if it did, PHY page 0xA43 is
  selected and the DMA was reset and halted; nothing else changes).
- `ethaddr` is only generated when unset (a saved environment could hold another address).
- SD controller: meaning of CLOCK bit 28 (ALWAYS_ON) versus CFG bit 18 and bit 23 (AUTO_CLK);
  CLOCK divider value 0; START bit 0; CMD_CFG bit 22 (RESP_NUM) and bit 23 (DATA_NUM); DELAY1/2,
  CALOUT and RXD/TXD (0x94) fields; whether the CMD_CFG LENGTH 0 in byte mode means 512.
- U-Boot's CLOCK at hand-over (0x0000_0359, 40 MHz) assumes the card accepted high speed; what BL2
  leaves in HHI_SD_EMMC_CLK_CNTL / HHI_NAND_CLK_CNTL (mux and divider).
- Whether an SD card in high-speed timing returns to default timing on CMD0.
- eMMC: RST_n_FUNCTION setting of the fitted part; whether U-Boot or the boot ROM left the eMMC
  initialised; HS_TIMING/BUS_WIDTH order (Linux switches timing before width, both orders are
  allowed by the eMMC standard).
- The response layout claim (RSP3 = bits 127:96 including CRC7 in RSP0 bits 7:1) is inferred from
  both drivers copying the registers without a shift into a decoder that expects that layout.
- Armbian U-Boot 2024.07 versus U-Boot master: the Ethernet glue, MDIO mux, RTL8211F and meson
  MMC drivers were read at master; Armbian patches were not checked.
- Datasheets (Amlogic S905X3, Synopsys DWC GMAC databook, RTL8211F) and the board schematic were
  not read.
