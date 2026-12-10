# Display, video decoding and GPU on Amlogic SM1 (BPI-M5 / BPI-M2 Pro): driver facts

Companion to `bpi-m5-port.md` (section 7 "Display", section 11 "Other controllers"),
`bpi-m5-usb.md` (power domains, reset controller) and `bpi-m5-net-mmc.md` (house style, the
"Measured on a BPI-M2 Pro" method). Targets, in order: (A) a display driver for the SoC's video
output that takes over the picture U-Boot set up (tear-free flips, a cursor plane, a scaled video
plane), with mode setting only assessed; (B) H.264 decoding on the Amlogic "VDEC"; (C) a scope
assessment of the Mali-G31.

Compiled 2026-12-10 from Linux mainline (master), U-Boot mainline (master), the linux-firmware
repository, Mesa's Panfrost tree and, where mainline is silent, Hardkernel's vendor kernel for the
ODROID-C4 (same S905X3/SM1 SoC). The board runs Armbian's U-Boot 2024.07; differences between that
release and master were not checked. Facts are restated as numbers and identifiers; no third-party
code is reproduced. **(unverified)** marks anything not confirmed in a primary source;
**(inference)** marks a conclusion drawn from the code rather than stated by it; **(computed)**
marks a register value assembled here from field definitions in the sources; **(vendor)** marks a
fact taken from the Amlogic vendor kernel only. All are collected in "Not verified" at the end.

Conventions: as in the companion documents. GIC INTID = SPI + 32. All registers are 32 bits wide
unless stated, little-endian. "Linux" = mainline Linux, "U-Boot" = mainline U-Boot. "RMW" =
read-modify-write of only the named bits.

## 0. Address map used in this document

| Block | Base | Notes |
|---|---|---|
| VPU (VIU, VPP, VENC, RDMA, OSD blend) | 0xFF90_0000, size 0x10_0000 | Registers are numbered in 32-bit words: register N is at **0xFF90_0000 + 4 x N** (Linux `_REG(N) = N << 2`). Example: VIU_OSD1_CTRL_STAT = 0x1A10 is at 0xFF90_6840 |
| HHI (clock gates, video PLL, HDMI PHY, memory power) | 0xFF63_C000 | Second `reg` of the `vpu` node ("hhi"); byte offsets below |
| Canvas table (DMC) | 0xFF63_8048, size 0x14 | DT node `canvas: video-lut@48` under `dmc: bus@38000`; U-Boot's tree gives `vpu` a third `reg` 0xFF63_8000/0x400 ("dmc") and uses +0x48 |
| HDMI TX | 0xFF60_0000, size 0x1_0000 | DesignWare core registers are **byte-wide** at 0xFF60_0000 + offset on G12A/SM1; Amlogic "TOP" registers at 0xFF60_8000 + 4 x N |
| DOS (video decoder cores) | 0xFF62_0000, size 0x1_0000 | `vdec` node "dos"; byte offsets |
| ESPARSER (elementary-stream parser) | 0xFFD0_E180, size 0xE4 | `vdec` node "esparser"; byte offsets |
| AO RTI (power domains) | 0xFF80_0000 | AO_RTI_GEN_PWR_SLEEP0 0xFF80_00E8, AO_RTI_GEN_PWR_ISO0 0xFF80_00EC |
| Reset controller | 0xFFD0_1004 | Pulse: write BIT(id % 32) to 0xFFD0_1004 + (id / 32) x 4. Level (active low): 0xFFD0_1080 + (id / 32) x 4 |
| Mali-G31 | 0xFFE4_0000, size 0x4_0000 | `mali: gpu@ffe40000` |

| Interrupt | DT | INTID |
|---|---|---|
| VPU vertical sync (`vpu`) | SPI 3, edge rising | 35 |
| HDMI TX (`hdmi_tx`, hot plug and core) | SPI 57, edge rising | 89 |
| VDEC mailbox (`vdec` "vdec") | SPI 44, edge rising | 76 |
| ESPARSER (`vdec` "esparser") | SPI 32, edge rising | 64 |
| Mali job / MMU / GPU | SPI 162 / 161 / 160, level high | 194 / 193 / 192 |

# Part A: the display pipeline (Amlogic VPU, Linux "meson DRM")

## A.1 The blocks and the data path (Linux `meson_drv.c`, `meson_viu.c`, `meson_vpp.c`, `meson_venc.c` DOC comments)

```
DRAM --canvas LUT--> VIU: OSD1, OSD2 (RGB planes), VD1, VD2 (YUV planes)
                      |  OSD1/OSD2 -> "OSD blend" (G12A/SM1: VIU_OSD_BLEND_*, 4 inputs)
                      v
                     VPP: VD scaler (pre-scale), OSD scaler (VPP_OSD_SC*), RGB->YUV matrix
                          for the OSD path (VPP_WRAP_OSD1_MATRIX_*), postblend (VD1 under OSD)
                      v
                     VENC: ENCP (progressive, HDMI), ENCI (480i/576i, CVBS), ENCL (LCD, unused)
                      v
                     HDMI TX: Amlogic TOP glue + Synopsys DesignWare HDMI core + Amlogic PHY
                              (PHY and pixel/TMDS clocks in HHI)
```

- Everything after the VIU works in YUV: the OSD's RGB is converted by the "VPP WRAP OSD1" matrix
  (RGB709 to YUV709 limited range, both in U-Boot and Linux), VD1 passes its YUV through, and the
  HDMI side converts back to RGB when the sink wants RGB (`meson_viu_init`, `meson_venc.c`).
- The pixel fetchers never take a physical address directly (except the OSD's AFBC path): they take
  an 8-bit **canvas index**; the canvas LUT in the DMC maps it to address, stride, height, block
  mode and byte swap (A.4).

## A.2 Device tree (Linux `meson-g12-common.dtsi`, `meson-sm1.dtsi`, `meson-sm1-bananapi.dtsi`; U-Boot `meson-g12-common-u-boot.dtsi`)

| Node | Facts |
|---|---|
| `vpu: vpu@ff900000` | `compatible = "amlogic,meson-g12a-vpu"`; `reg` 0xFF90_0000/0x10_0000 "vpu", 0xFF63_C000/0x1000 "hhi" (U-Boot's tree adds 0xFF63_8000/0x400 "dmc"); `interrupts = <GIC_SPI 3 IRQ_TYPE_EDGE_RISING>`; `amlogic,canvas = <&canvas>`; SM1: `power-domains = <&pwrc PWRC_SM1_VPU_ID>` (id 0); ports 0 CVBS VDAC, 1 HDMI TX, 2 DPI/MIPI-DSI. No `clocks`, `resets` of its own: those hang off the power domain |
| `canvas: video-lut@48` | `compatible = "amlogic,canvas"`, `reg` 0xFF63_8048/0x14; no clock, no interrupt, no power domain (it is a DMC register file) |
| `hdmi_tx: hdmi-tx@0` (under `apb: bus@ff600000`) | `compatible = "amlogic,meson-g12a-dw-hdmi"`, `reg` 0xFF60_0000/0x1_0000 (U-Boot's tree adds "hhi" 0xFF63_C000/0x1000); SPI 57 edge; `resets` HDMITX_CAPB3 (19), HDMITX_PHY (66), HDMITX (79) (names in the DT are listed "hdmitx_apb", "hdmitx", "hdmitx_phy" against that order); `clocks` "isfr" CLKID_HDMI, "iahb" CLKID_HTX_PCLK (HHI_GCLK_MPEG2 bit 4), "venci" CLKID_VPU_INTR (HHI_GCLK_MPEG2 bit 25); assigned: HDMI_SEL parent xtal, HDMI 24 MHz; SM1: power domain VPU. Board: `status = "okay"`, pins `hdmitx_hpd_pins` + `hdmitx_ddc_pins`, `hdmi-supply = <&dc_in>`, port 1 to a type-A `hdmi-connector` |
| `simplefb_hdmi`, `simplefb_cvbs` (in `/chosen`) | see `bpi-m5-port.md` section 7: U-Boot fills one of them at `booti` |
| `pwrc` (VPU domain) | `"amlogic,meson-sm1-pwrc"`; resets for the VPU domain: VIU (5), VENC (10), VCBUS (13), BT656, RDMA, VENCI (134), VENCP (135), VDAC, VDI6, VENCL (141), VID_LOCK; clocks "vpu" CLKID_VPU, "vapb" CLKID_VAPB, assigned: VPU_0 from FCLK_DIV3 at 666 666 666 Hz, VAPB_0 from FCLK_DIV4 at 250 MHz, glitch-free muxes on the `_0` halves |
| `vdec`, `mali` | Part B and C |

SM1 VPU power domain (`meson-ee-pwrc.c`, `sm1_pwrc_vpu = SM1_EE_PD(8)`, `sm1_pwrc_mem_vpu`):
AO_RTI_GEN_PWR_SLEEP0 bit 8 and AO_RTI_GEN_PWR_ISO0 bit 8; memories in HHI_VPU_MEM_PD_REG0
(+0x104), REG1 (+0x108), REG2 (+0x134), REG3 (+0x10C) all 32 bits (2-bit fields), REG4 (+0x110)
bits 7:0, and HHI_MEM_PD_REG0 (+0x100) bits 15:8. Linux marks the domain `GENPD_FLAG_ALWAYS_ON`
when it finds it on at boot (its TOFIX comment in `meson_ee_pwrc_init_domain`: the bootloader may
have left the pipeline running, and switching the domain off could cause system errors). **A driver that takes over must never power this domain off or pulse
its resets**: that blanks the screen and needs the full mode set to recover.

## A.3 What U-Boot leaves running (HDMI plugged in at power-on)

From U-Boot `meson_vpu.c` (`meson_vpu_probe`, `meson_vpu_setup_mode`), `meson_vpu_init.c`
(`meson_vpu_init`), `meson_plane.c` (`meson_vpu_setup_plane`), `meson_canvas.c`, `meson_venc.c`
(`meson_venc_hdmi_mode_set`, `meson_venc_hdmi_get_dmt_vmode`), `meson_vclk.c`,
`meson_dw_hdmi.c`, `dw_hdmi.c`, `boot/bootm.c` (`bootm_final`), `drivers/core/root.c`
(`dm_remove_devices_active`). Values for the bench's 1280x720 are **(computed)** unless marked.

1. **Power domain**: the VPU domain is switched on by U-Boot's `meson-ee-pwrc` (same sequence as
   Linux: SLEEP0 bit 8 clear, 20 us, memories on, 20 us, resets asserted, ISO0 bit 8 clear, resets
   released, clocks on). The measured HHI_MEM_PD_REG0 = 0xFFFC_00F3 (`bpi-m5-net-mmc.md`) has bits
   15:8 clear: the VPU's HHI memories are on.
2. **Clocks**: VPU 666 MHz from FCLK_DIV3, VAPB 250 MHz from FCLK_DIV4 (DT assigned rates; whether
   U-Boot's clock driver applies them or BL2's defaults remain is **(unverified)**). HDMI "isfr"
   clock: HHI_HDMI_CLK_CNTL (0xFF63_C1CC) bits 15:0 = 0x0100 (xtal, divider 1, gate on;
   `meson_dw_hdmi_phy_init`). The video PLL (HHI_HDMI_PLL_CNTL at 0xFF63_C320..0xFF63_C338) runs at
   2.97 GHz for 74.25 MHz and 148.5 MHz pixel clocks (U-Boot `params[]`: 74.25 MHz = 2.97 GHz /
   2 / 2 / 2 / 5, 148.5 MHz = 2.97 GHz / 1 / 2 / 2 / 5).
3. **`meson_vpu_init`** (every boot, before the mode): read arbiter ports (VPU_RDARB_MODE_L1C1 =
   slaves dc0, dc5 to port 1 etc., same values as Linux `meson_vpu_init`); CVBS DAC off
   (HHI_VDAC_CNTL0_G12A +0x2EC = 0, CNTL1_G12A +0x2F0 = 8, VENC_VDAC_SETTING = 0xFF); HDMI PHY off
   (HHI_HDMI_PHY_CNTL0 = 0); VPU_HDMI_SETTING bits 1:0 cleared; ENCI, ENCP, ENCL disabled;
   **VENC_INTCTRL = 0 (vsync interrupt off)**; DOLBY_PATH_CTRL = 0xF; VPP_OFIFO_SIZE = 0xFFF0_1000;
   VPP_HOLD_LINES = 0x0404; OSD scalers off; VPP_SC_MISC = 0x0000_8404; VPP_VADJ_CTRL = 2; the OSD
   scaler coefficients (33 words each, horizontal and vertical, "4-point B-spline") and **the VD
   scaler coefficients (33 words each, "bicubic")**; OSD1 and OSD2 disabled; the G12A OSD matrix
   (RGB709 to YUV709 limited, enable bit 0 of VPP_WRAP_OSD1_MATRIX_EN_CTRL); OSD1/OSD2 FIFO control
   = 0x0282_0081; OSD1/OSD2 CTRL_STAT2 bits 13:6 (alpha replace value) = 0xFF; VD1 AFBC off;
   VD1/VD2 luma FIFO size = 0x00FF_00C0; VIU_OSD_BLEND_CTRL = 0x8F10_0001; OSD1_BLEND_SRC_CTRL =
   OSD2_BLEND_SRC_CTRL = 0x0010_0000 (path select); VD1/VD2_BLEND_SRC_CTRL = 0; blend dummy data
   and alpha = 0.
4. **Mode**: the first EDID detailed timing that is progressive, 640..1920 x 480..1200 is used
   (`meson_venc_hdmi_supported_mode`). U-Boot always programs ENCP from the generic "DMT" formula
   (`meson_venc_hdmi_get_dmt_vmode`, also for CEA modes): ENCP_VIDEO_MAX_PXCNT = htotal - 1,
   HAVON_BEGIN = hback + hsync, VAVON_BLINE = vback + vsync, MAX_LNCNT = vtotal - 1, then
   ENCP_VIDEO_EN = 1, VPU_VIU_VENC_MUX_CTRL = 0xA (VIU1 and VIU2 to ENCP), VPU_HDMI_SETTING =
   ENCP data (bit 1) | sync inversions (bits 2, 3 when the EDID says positive sync) | output
   order CbYCr (4 << 5). For CEA 720p60 (1650 x 750 total, +H +V sync) that is MAX_PXCNT 1649,
   HAVON_BEGIN 260, HAVON_END 1539, VAVON_BLINE 25, VAVON_ELINE 744, MAX_LNCNT 749,
   VPU_HDMI_SETTING 0x8E **(computed; depends on the bench monitor's EDID)**.
5. **OSD1 scans the framebuffer** (`meson_vpu_setup_plane`, G12A branch):
   - VPP_PREBLEND_VD1_V_START_END = 2303 (0x8FF); VPP_POSTBLEND_H_SIZE = width | height << 16
     (0x02D0_0500); VPP_OSD1_BLD_H_SCOPE = width - 1 (0x4FF); VPP_OSD1_BLD_V_SCOPE = height - 1
     (0x2CF); VPP_OUT_H_V_SIZE = width << 16 | height (0x0500_02D0).
   - VIU_OSD1_CTRL_STAT = OSD enable (bit 21) | global alpha 0xFF (bits 20:12) | block 0 enable
     (bit 0) = **0x002F_F001**.
   - VIU_OSD1_BLK0_CFG_W0 = canvas **0x4E** << 16 | little endian (bit 15) | 32 bpp (5 << 8) |
     ARGB matrix (1 << 2) = **0x004E_8504**; CTRL_STAT2 bit 14 (alpha replace enable: the pixel's
     alpha byte is ignored and 0xFF used, "x8r8g8b8").
   - W1 = (width - 1) << 16 = 0x04FF_0000, W2 = (height - 1) << 16 = 0x02CF_0000 (source window),
     W3 = W1, W4 = W2 (destination window). OSD scaler disabled (progressive output).
   - Canvas 0x4E = framebuffer address, stride width x 4, height, no wrap, linear, no byte swap:
     DATAL = 0x0FF8_D800, DATAH = 0x0005_A050 for 0x7FC6_C000 / 5120 / 720.
   - VIU_OSD_BLEND_DIN0_SCOPE_H = 0x04FF_0000, _V = 0x02CF_0000; VIU_OSD_BLEND_BLEND0_SIZE =
     BLEND1_SIZE = **width << 16 | height** (0x0500_02D0; Linux and the vendor kernel write
     height << 16 | width, see A.15); OSD1_BLEND_SRC_CTRL |= 3 << 8 (postblend source OSD1) =
     0x0010_0300.
6. **Framebuffer memory**: fb_size = ALIGN(w x h x 4 + 64 KiB, 4 KiB), base = end of `bi_dram[0]` -
   fb_size. On the 2 GiB M2 Pro at 1280x720: 0x8000_0000 - 0x39_4000 = **0x7FC6_C000** (matches the
   address seen on the bench). It is not reserved: `/memory` is shrunk to end below it
   (`fdt_fixup_memory_banks`) and the node gets `reg`, `width`, `height`, `stride`, `format =
   "x8r8g8b8"`, `status = "okay"`. U-Boot draws with the CPU through the cache and flushes it
   (`video_set_flush_dcache`).
7. **At `booti`**: `bootm_final` calls `board_quiesce_devices` then `dm_remove_devices_active`,
   which only removes devices flagged for DMA or OS preparation; the VPU driver has neither flag
   (its flags are `DM_FLAG_PRE_RELOC | DM_FLAG_LEAVE_PD_ON`) and no `remove` method, so **the whole
   pipeline keeps scanning out after the jump (inference; seen working on the bench: the picture
   survives and RustPi's simple-framebuffer driver draws into it)**.
8. **CVBS fallback**: without HPD within 1 s (10 x 100 ms polls) U-Boot programs 720x576
   interlaced on ENCI (VPU_VIU_VENC_MUX_CTRL = 0x5) and uses the OSD vertical scaler as a 2:1
   field selector (VPP_OSD_SC_CTRL0 = 0xC, VPP_OSD_VSC_CTRL0 with bit 23 interlace and bit 24
   enable). A take-over driver must detect this (mux value, or the node's `amlogic,pipeline =
   "vpu-cvbs"`) and either leave it alone or handle interlace.

## A.4 The canvas table (Linux `drivers/soc/amlogic/meson-canvas.c`, U-Boot `meson_canvas.c`)

256 entries, programmed indirectly through three DMC registers:

| Register | Address | Contents |
|---|---|---|
| DMC_CAV_LUT_DATAL | 0xFF63_8048 | bits 28:0 = address >> 3 (8-byte units, so addresses below 4 GiB, 8-byte aligned); bits 31:29 = low 3 bits of (stride >> 3) |
| DMC_CAV_LUT_DATAH | 0xFF63_804C | bits 8:0 = (stride >> 3) >> 3 (so stride is a 12-bit count of 8-byte units: at most 32 760 bytes); bits 21:9 = height in lines (13 bits); bits 23:22 = wrap (0 none, 1 X, 2 Y); bits 25:24 = block mode (0 linear, 1 32x32, 2 64x64); bits 29:26 = byte swap (0 none, 1 swap 16, 3 swap 32, 7 swap 64, 0xF swap 128; "amlogic,canvas" supports it) |
| DMC_CAV_LUT_ADDR | 0xFF63_8050 | bit 9 = write enable, bit 8 = read enable (defined, unused by Linux), bits 7:0 = canvas index |

Programming one entry (`meson_canvas_config`): write DATAL, write DATAH, write ADDR = 0x200 |
index, then **read DATAH back** (Linux's comment: the read-back makes sure the writes have landed). Linux
does this under a spinlock with interrupts off: the three writes are one transaction and must not
interleave with another CPU's canvas write. Linux rounds address and stride up by 7 before
shifting; pass aligned values.

Index use: U-Boot hard-codes 0x4E for OSD1. Linux allocates indices from 0 upward from one shared
pool (DRM takes 4: OSD1, VD1 planes 0..2; the decoder takes 2 per NV12 picture). RustPi should give
fixed ranges to each user (for example OSD 0x40..0x4F, VD1 0x50..0x5F, decoder 0x80..0xDF)
**(recommendation; whether the firmware or the boot ROM reserve indices is unverified)**.

The RGB planes use byte swap 0 with the OSD's own little-endian bit (A.5); the YUV planes (VD1 and
the decoder's output) use **swap 64 (7)**, which is what makes the memory layout standard NV12
(Linux `meson_crtc_irq`, `vdec_helpers.c`).

## A.5 OSD1 (and OSD2) registers (Linux `meson_viu.h`, `meson_registers.h`, `meson_plane.c`)

| Register | Number | Address | Fields |
|---|---|---|---|
| VIU_OSD1_CTRL_STAT | 0x1A10 | 0xFF90_6840 | 0 block 0 enable; 2 linear address mode (AFBC only in Linux); 21 OSD enable; 20:12 global alpha, **9 bits: 0x100 = opaque** (Linux writes 0x100, U-Boot 0xFF); 31 "config sync enable" (Linux sets it only with AFBC). **Measured: bit 21 does not read back what was written**: it reads 0 during the vertical blanking (in the vertical-sync interrupt, and in a thread right after it) and 1 during the active picture, after writes of 0 and of 1 alike (bits 23:16 of CTRL_STAT2 behave the same way). Never read-modify-write this word in the interrupt (it switches OSD1 off); write it whole from a value read in thread context ("The video plane on the board") |
| VIU_OSD1_CTRL_STAT2 | 0x1A2D | 0xFF90_68B4 | 14 alpha replace enable (pixel alpha replaced by the value in 13:6); 13:6 replace value (0xFF); 15 Mali AFBC path (GXM); 1 pending status clean (AFBC) |
| VIU_OSD1_BLK0_CFG_W0 | 0x1A1B | 0xFF90_686C | 23:16 canvas index; 15 little endian (1 for normal buffers); 11:8 block mode (3 = 4:2:2, 4 = 16 bpp, 5 = 32 bpp, 7 = 24 bpp); 7 RGB output (GXBB only, leave 0); 5:2 colour matrix (32 bpp: 0 RGBA, 1 ARGB, 2 ABGR, 3 BGRA; 16 bpp: 4 RGB565); 1 interlace enable, 0 odd field; 30 Mali AFBC source |
| VIU_OSD1_BLK0_CFG_W1 | 0x1A1C | 0xFF90_6870 | source x: (x_end_inclusive << 16) \| x_start |
| VIU_OSD1_BLK0_CFG_W2 | 0x1A1D | 0xFF90_6874 | source y: (y_end << 16) \| y_start |
| VIU_OSD1_BLK0_CFG_W3 | 0x1A1E | 0xFF90_6878 | destination x on screen: (x_end << 16) \| x_start |
| VIU_OSD1_BLK0_CFG_W4 | 0x1A13 | 0xFF90_684C | destination y: (y_end << 16) \| y_start (note the odd register number) |
| VIU_OSD1_FIFO_CTRL_STAT | 0x1A2B | 0xFF90_68AC | 0 urgent; 9:5 hold FIFO lines; 18:12 FIFO depth / 8; 23:22 words per burst code; 27:24 FIFO limit / 16; burst length bits 31 and 11:10. U-Boot 0x0282_0081, Linux G12A 0x0282_07E1 (31 hold lines, burst 32) **(computed)** |
| VIU_OSD1_MALI_UNPACK_CTRL | 0x1A2F | 0xFF90_68BC | 31 AFBC unpack; 15:0 AFBC channel reorder; bit 28 "premultiplied" per the vendor kernel **(vendor)** |
| OSD2 equivalents | CTRL_STAT 0x1A30, CTRL_STAT2 0x1A4D, BLK0_CFG_W0..W3 0x1A3B..0x1A3E, W4 0x1A64, FIFO 0x1A4B, MALI_UNPACK 0x1ABD | 0xFF90_68C0, 0xFF90_6934, 0xFF90_68EC..0xFF90_68F8, 0xFF90_6990, 0xFF90_692C, 0xFF90_6AF4 | same layout as OSD1 |

Formats Linux offers on OSD1: ARGB8888, ABGR8888, XRGB8888, XBGR8888 (block mode 5), RGB888 (7),
RGB565 (4). RustPi's `0xAARRGGBB` little-endian word is ARGB8888: W0 = canvas << 16 | 0x8504;
clear CTRL_STAT2 bit 14 to use the pixel alpha, set it for "x" formats.

OSD scaler (VPP_OSD_*, numbers 0x1DC0..0x1DCD): Linux only allows **upscaling up to 5x and no
downscaling** on the primary plane (`meson_plane_atomic_check`), phase step = (src << 18 / dst)
<< 6 horizontally, (src << 20 / dst) << 4 vertically, bank length 4. Not needed when the plane
matches the mode.

## A.6 The G12A/SM1 blend path (Linux `meson_viu_init`, `meson_crtc.c`; vendor `osd_hw.c` `set_blend_reg`)

| Register | Number / address | Linux / U-Boot value and meaning |
|---|---|---|
| VIU_OSD_BLEND_CTRL | 0x39B0 / 0xFF90_E6C0 | 0x8F10_0001: bits 15:0 input reorder (nibble n = which OSD feeds blend input n, 1 = OSD1, 2 = OSD2, 3 = OSD3, 0 none); 23:20 input enable (1 = input 0 only); routing bits 24 (Linux: blend1 input 3 bypassed to output 1), 25 (blend1 output bypassed to blend2), 26 (input 0 bypassed to output 0; vendor names for 24/25: input 3 / input 2 OSD select); 28:27 blend2 premultiplied enable (1); 31:29 hold lines (4). Vendor names for 19:16: per-input premultiplied enable **(vendor)** |
| VIU_OSD_BLEND_CTRL1 | 0x39C0 / 0xFF90_E700 | Not written by Linux. Vendor (`set_blend_reg`): `(osd1_alpha_div) \| 3 << 4 \| (osd2_alpha_div) << 12 \| 3 << 16`, with `osd1_alpha_div = 1` exactly when `postbld_osd1_premult` would be 1, i.e. when OSD1 reaches the VPP through the blend core (not bypassed); the same function then writes OSD1_BLEND_SRC_CTRL with bit 16 **0**. So the vendor never gives the postblend premultiplied OSD pixels: the blend core's premultiplied output is divided by its alpha first **(vendor)**. Measured 0 after U-Boot |
| VIU_OSD1_MALI_UNPACK_CTRL | 0x1A2F / 0xFF90_68BC | Vendor `osd_setting_order`: bit 28 = 1 for a layer whose blend mode is premultiplied, unless the blend core is bypassed (`osd_set_blend_bypass` clears it and sets VIU_OSD_BLEND_CTRL bit 26). The vendor's input flag for the blend core **(vendor)** |
| VIU_OSD_BLEND_DINn_SCOPE_H/V | 0x39B1 + 2n / 0x39B2 + 2n (0xFF90_E6C4 + 8n, 0xFF90_E6C8 + 8n) | where input n sits on screen: (end << 16) \| start |
| VIU_OSD_BLEND_BLEND0_SIZE, BLEND1_SIZE | 0x39BB / 0xFF90_E6EC, 0x39BC / 0xFF90_E6F0 | blend output size; Linux and vendor: height << 16 \| width |
| VIU_OSD_BLEND_DUMMY_DATA0 / DUMMY_ALPHA | 0x39B9 / 0x39BA | background of the OSD blender (0; the vendor's single-layer default writes data 0x80_8080 with alpha 0) |
| VIU_OSD_BLEND_RO_CURRENT_XY | 0x39BF / 0xFF90_E6FC | the blend core's position (read only); measured still (0x0004_0000) while OSD1 bypasses the core |
| VPP_OSD1_BLD_H_SCOPE / V_SCOPE | 0x1DF5 / 0xFF90_77D4, 0x1DF6 / 0xFF90_77D8 | where the OSD blend output sits in the postblend: (start << 16) \| end |
| VPP_OSD2_BLD_H_SCOPE / V_SCOPE | 0x1DF7 / 0xFF90_77DC, 0x1DF8 / 0xFF90_77E0 | same for the second OSD slot |
| OSD1_BLEND_SRC_CTRL | 0x1DFD / 0xFF90_77F4 | 11:8 postblend source (1 VD1, 2 VD2, 3 OSD1, 4 OSD2); 20 path select enable; vendor: 16 postblend premultiplied, 3:0 / 4 preblend source / premultiplied |
| OSD2_BLEND_SRC_CTRL | 0x1DFE / 0xFF90_77F8 | same for the second OSD slot (U-Boot/Linux: 0x0010_0000, nothing) |
| VD1_BLEND_SRC_CTRL | 0x1DFB / 0xFF90_77EC | 3:0 preblend source, 4 preblend premultiplied, 11:8 postblend source, 16 postblend premultiplied. Linux enables VD1 with 0x0001_0111, disables with 0 |
| VD2_BLEND_SRC_CTRL | 0x1DFC / 0xFF90_77F0 | 0 |
| VPP_POSTBLEND_H_SIZE | 0x1D21 / 0xFF90_7484 | width \| height << 16 |
| VPP_OUT_H_V_SIZE | 0x1DA5 / 0xFF90_7694 | width << 16 \| height |
| VPP_MISC | 0x1D26 / 0xFF90_7498 | the pre-G12A blend enables (bits 6..17); on G12A neither U-Boot nor Linux writes it |

**Premultiplied OSD pixels over video (the arithmetic).** The OSD's RGB reaches the postblend
through the RGB to YUV matrix, which adds the limited-range offsets (16, 128, 128) to every
pixel, transparent ones included. Write P = a x C for a premultiplied pixel, M the matrix, o
its offsets, V the video's YUV. The right result is `M P + a o + (1 - a) V`. The postblend
offers two blends of what the matrix gives it:

- straight: `a (M X + o) + (1 - a) V`. With X = P (premultiplied pixels as they are) the
  colour is weighted by alpha twice (too dark: measured). With X = C, i.e. the pixel divided
  by its alpha before the matrix, it is exactly right: the offsets get their alpha weight.
- premultiplied (OSD1_BLEND_SRC_CTRL bit 16): `M X + o + (1 - a) V`: the offsets are added
  whatever the alpha, so a transparent pixel adds (16, 128, 128) to the video (the measured
  magenta). No setting of this bit is right while the matrix sits before the postblend.

So the division belongs before the matrix, which is what the vendor's "alpha divide" is
(`VIU_OSD_BLEND_CTRL1` bit 0, at the OSD blend's output), paired by the vendor with a straight
postblend and with OSD1 routed through the blend core and marked premultiplied there
(`VIU_OSD1_MALI_UNPACK_CTRL` bit 28). Moving the conversion after the blend (VD1 converted
to RGB, a post-blend matrix back to YUV) would also be exact but needs matrices with no
mainline reference on SM1. The driver's modes are `vibe_vpu::video::Blend`; what each did on
the board is in "The video plane on the board".

Z-order: Linux gives the VD1 overlay an immutable zpos 0 and the OSD primary zpos 1 (its comment: the video
plane is, for now, always at the back): **video under the desktop is the default arrangement**. The
order inside the postblend is source slot VD1, VD2, OSD1, OSD2 from bottom to top **(inference from
the slot names and Linux's zpos; unverified)**.

## A.7 Latching and the vertical-sync interrupt (Linux `meson_drv.c` `meson_irq`, `meson_crtc.c`, `meson_venc.c`)

- Enable: VENC_INTCTRL (0x1B6E, 0xFF90_6DB8) = **0x2** (`VENC_INTCTRL_ENCI_LNRST_INT_EN`, bit 1;
  Linux uses the ENCI bit for every output except MIPI-DSI, which uses bit 9 ENCP_LNRST), and set
  HHI_GCLK_MPEG2 (0xFF63_C148) **bit 25** (`vpu_intr` gate). Disable: clear bit 25, VENC_INTCTRL = 0.
  U-Boot leaves it disabled.
- GIC: SPI 3 (INTID 35), edge rising.
- Handler: Linux reads VENC_INTFLAG (0x1B6F, 0xFF90_6DBC) and discards the value, then does all
  pending plane updates (`meson_crtc_irq`). Whether the read is what acknowledges the source is
  **(unverified)**; do the read first, as Linux does.
- What Linux writes in the handler (and only there, for a running plane): VIU_OSD1_CTRL_STAT,
  CTRL_STAT2, BLK0_CFG_W0..W4, the OSD scaler registers, **the OSD1 canvas entry (address)**, the
  G12A blend scopes and sizes, OSD1_BLEND_SRC_CTRL bits 9:8, and for VD1 the canvases, all VD1_IF0
  and VPP scaler registers and VD1_BLEND_SRC_CTRL. Nothing in mainline states which of these are
  double-buffered by the hardware; the vendor kernel also queues all of them for the vsync (its
  `VSYNCOSD_WR_MPEG_REG`, through the RDMA). **Treat every plane register and every canvas entry as
  taking effect immediately**: change them only in the vsync handler, right after the interrupt.
- Hardware alternative: the VPU "RDMA" replays a list of (register number, value) pairs from DRAM
  on the next vsync (`meson_rdma.c`; RDMA_AHB_START_ADDR_1 0x1102 / 0xFF90_4408, END_ADDR_1 0x1103
  / 0xFF90_440C, RDMA_ACCESS_AUTO 0x1110 / 0xFF90_4440 with channel-1 trigger bits 15:8 = 1 (vsync),
  RDMA_CTRL 0x1114 / 0xFF90_4450 with bits 7:6 set, write burst 3 in 5:4, soft reset bit 1). Linux
  uses it only for AFBC; it would remove the interrupt-latency constraint **(not tried by any
  mainline path)**.
- Where in the frame the interrupt fires is not stated anywhere. Measure it on the bench: read
  VPP_POSTBLEND_CURRENT_XY (0x1D25, 0xFF90_7494) or VIU_OSD_BLEND_RO_CURRENT_XY (0x39BF,
  0xFF90_E6FC) at the start of the handler, against the mode's active area (meaning of the fields
  **unverified**). At 720p60 and 1080p60 the whole vertical blanking lasts about 0.67 ms (30 of 750
  and 45 of 1125 lines).

## A.8 Tear-free page flip on the existing mode

Two ways, both used by somebody:

1. **Rewrite the canvas** (Linux: one canvas per plane, address updated in the vsync handler):
   in the handler, program canvas `osd1_canvas` with the new buffer's address (same stride and
   height). Six register accesses.
2. **Two canvases** (one per buffer, programmed once): in the handler, write BLK0_CFG_W0 with the
   other canvas index in bits 23:16. One register write; the canvas LUT is never touched while
   scanning. Preferable, provided W0 is not latched mid-frame differently from the LUT **(the vendor
   kernel reprograms the canvas at each flip instead; unverified which is safer)**.

Sequence (RustPi): finish drawing; clean the back buffer's dirty lines to the point of coherency
(the VPU does not snoop CPU caches: same non-coherent DMA as USB and MMC on this SoC); arm the
flip; in the next vsync handler do 1 or 2; the old buffer is free after the *following* vsync
(the scanout of the frame in progress at the time of the write may still read it if the write did
not land in blanking). Report flip completion at that point. A first test: alternate two buffers of
different solid colours every frame and look for horizontal seams.

## A.9 Framebuffer memory constraints

- Physical address below 4 GiB (canvas address field: 29 bits of 8-byte units) and 8-byte
  aligned; stride a multiple of 8 bytes, at most 32 760 bytes (Linux allocates dumb buffers with a
  **64-byte aligned stride** and page-aligned size; use that).
- **Physically contiguous** for the whole buffer: no IOMMU in front of the VPU. 1280x720 x 4 =
  3.52 MiB, 1920x1080 x 4 = 7.91 MiB per buffer; double buffering doubles it. U-Boot's region
  (fb_size = picture + 64 KiB) holds one buffer only: the second must come from the buddy allocator
  (a 4 MiB or 8 MiB block).
- Not in the `no-map` firmware hole (0x0500_0000..0x072F_FFFF). No other DMC restriction is
  documented for the VPU **(unverified: the DMC has protection ranges used by the vendor's secure
  video path)**.
- Cache: non-coherent; clean before each flip (A.8), or map the buffers Normal non-cacheable /
  write-combining.

## A.10 A second plane for a hardware cursor: OSD2

- **Mainline does not drive OSD2 on G12A/SM1**: `meson_viu.c` lists OSD2 among the missing
  features (it would need interlace switching at each vsync), `meson_vpp.c` lists OSD2 for a cursor. The vendor kernel uses OSD2 as a hardware cursor on this SoC (its
  `hw_cursor_en`, `osd_cursor_hw`) **(vendor)**. The registers exist and U-Boot initialises OSD2's
  FIFO and alpha-replace value (A.3 step 3); `VIU_OSD3_*` (0x3D80..) also exists.
- Formats and layout: as OSD1 (A.5), own canvas, own FIFO register. A cursor plane would be:
  canvas C2 = cursor image (64x64 x 4 = 16 KiB, stride 256; 128x128 = 64 KiB, stride 512),
  BLK0_CFG_W0 = C2 << 16 | 0x8504 (ARGB), CTRL_STAT2 bit 14 clear (use alpha), W1/W2 = source
  window, W3/W4 = position on screen, CTRL_STAT = 0x0030_0001.
- Routing (the unknown part): the vendor puts a second layer on OSD-blend input 3 (reorder nibble 3
  = 2, input-enable bits 0 and 3; its comment requires the enable field to start from 5, bits 0 and
  2, as a workaround for a shift problem) with DIN3 scopes at the cursor's position,
  or routes the blend's second output to the VPP's second OSD slot (OSD2_BLEND_SRC_CTRL source 4,
  VPP_OSD2_BLD_H/V_SCOPE) **(vendor; no mainline reference; every value here needs a bench test)**.
- Position updates: per frame, in the vsync handler (W3/W4 and the blend input's scopes together).
  Negative positions cannot be expressed: clip by moving the source window (W1/W2 start) and
  clamping the destination at 0, as the vendor does (it clips the cursor by hand at the screen edges)
  **(vendor)**.
- No scaling needed (the OSD scaler belongs to OSD1 in Linux's setup: VPP_OSD_SC_CTRL0 bit 2 "select
  OSD1").
- Until OSD2 routing is proven, the software cursor stays the fallback (the current state).

## A.11 The video plane VD1 (Linux `meson_overlay.c`, `meson_crtc.c`, `meson_vpp.c`)

### Formats and canvases

| Format | VD1_IF0_GEN_REG extra bits | VD1_IF0_CANVAS0 | VD1_IF0_GEN_REG2 | VIU_VD1_FMT_CTRL |
|---|---|---|---|---|
| NV12 | separate planes (bit 1) | luma canvas in 7:0, chroma canvas in 15:8 and 23:16 | color map 1 (NV21: 2) | 0x0031_0C11: Y/C horizontal ratio 1 (/2), horizontal format enable, vertical repeat line 0, initial phase 12, phase step 8 (/4), vertical format enable |
| YUV420 planar (3 planes) | bit 1 | Y 7:0, U 15:8, V 23:16 | 0 | same as NV12 |
| YUYV 4:2:2 packed | bytes per pixel 1 (bits 15:14 = 1) | one canvas in all three | 0 | phase step 16 (/2) instead of 8 |
| YUV444 / 422 / 411 / 410 planar | bit 1 | three canvases | 0 | ratios per format |
| Amlogic compressed (AFBC "FBC") | (VD1 AFBC path) | - | - | - |

Canvases (Linux `meson_crtc_irq`): one per plane, address = plane start, stride = the plane's
pitch, height = the plane's height (H for luma, H/2 for NV12 chroma), wrap none, linear, **byte swap
64 (7)**. A picture decoded by Part B already has its two canvases (stride ALIGN(W, 32), endian 7):
reuse those indices directly (zero copy).

### The scaler (Linux `meson_overlay_setup_scaler_params`, `meson_overlay_get_vertical_phase`)

Inputs: source W x H (after crop at (cx, cy)), destination rectangle (x, y, w, h) on a screen of
CW x CH. Linux's limits: scale factor between 1/5 and 5 in each direction
(`meson_overlay_atomic_check`), screen at most 3840x2160.

1. ratio_x = ceil((W << 18) / w); ratio_y = floor((H << 18) / h).
2. Vertical phase (progressive): offset_out = ratio_y >> 10 when ratio_y > 1 << 18 (downscaling),
   else 0; repeat_skip = number of whole 1024 steps in offset_out, phase = (remainder) >> 2; if
   phase > 0x100 add 1 to repeat_skip; phase &= 0xFF; repeat_skip capped at 5; repeat code =
   {0x24, 0x04, 0x68, 0x48, 0x28, 0x08}[repeat_skip].
3. Vertical: start = y + h/2 - ((H << 17) / ratio_y), end = (H << 18) / ratio_y + start - 1;
   first source line vd_start = 0 when start >= y (else the lines above the screen top, scaled);
   vd_end = min(vd_start + ((visible_h x ratio_y) >> 18), H - 1); vsc_start = max(start, y, 0),
   vsc_end = min(end, CH - 1, y + h - 1).
4. Horizontal: the same with x, w, W, ratio_x giving hd_start/hd_end and hsc_start/hsc_end.
   (RustPi keeps these windows but not Linux's phase steps and vertical phase: it steps by
   `(n_in - 1) / (n_out - 1)` from phase 0, so the last output sample is the last source pixel;
   Linux's steps leave the right and bottom edge lines out: "The video plane on the board".)
5. Crop: Linux adds `crop_left` to the vertical lines and `crop_top` to the horizontal ones,
   which looks swapped; with no crop it does not matter **(apparent Linux bug; add cy to vd_* and
   cx to hd_*)**.

### Minimal register set: NV12 W x H at physical P (luma), P + stride x H (chroma), scaled into (x, y, w, h), under the desktop

On G12A/SM1 the VD1 interface registers moved: add **0x17B0** to the register numbers in
`meson_registers.h` (Linux `MESON_G12A_VIU_OFFSET` = 0x5EC0 bytes). Addresses below include it.

One-time (U-Boot already did all but the last line, A.3): VD scaler coefficients (VPP_SCALE_COEF_IDX
0x1D03 = 0 then 33 words to VPP_SCALE_COEF 0x1D04, then index 0x100 (bit 8, horizontal) and 33
more); VD1_IF0_LUMA_FIFO_SIZE (0x1A63, 0xFF90_698C) = 0x00FF_00C0; VPP_PREBLEND_VD1_V_START_END
(0x1D1B) = 0x8FF; VPP_HOLD_LINES = 0x0404. Then, for each picture, in the vsync handler, in Linux's
order:

| # | Register | Address | Value (NV12, progressive) |
|---|---|---|---|
| 1 | canvas Cc (chroma) | A.4 | P + stride x H, stride, H / 2, endian 7 |
| 2 | canvas Cy (luma) | A.4 | P, stride, H, endian 7 |
| 3 | AFBC_ENABLE (0x1AE0) | 0xFF90_6B80 | 0 |
| 4 | VD1_IF0_GEN_REG (0x3200) | 0xFF90_C800 | **0x1848_0043**: urgent chroma (28), urgent luma (27), hold lines 9 (24:19), chroma repeat last line (6), separate planes (1), enable (0). Linux writes the same value to VD2_IF0_GEN_REG (0xFF90_C880) |
| 5 | VD1_IF0_GEN_REG2 (0x321D) | 0xFF90_C874 | 1 (NV12) / 2 (NV21) |
| 6 | VIU_VD1_FMT_CTRL (0x3218) | 0xFF90_C860 | 0x0031_0C11 (also written to VIU_VD2_FMT_CTRL) |
| 7 | VIU_VD1_FMT_W (0x3219) | 0xFF90_C864 | (hd_end - hd_start + 1) << 16 \| (hd_end/2 - hd_start/2 + 1) |
| 8 | VD1_IF0_CANVAS0 / CANVAS1 (0x3201 / 0x3202) | 0xFF90_C804 / 0xFF90_C808 | Cc << 16 \| Cc << 8 \| Cy |
| 9 | VD1_IF0_LUMA_X0 / X1 (0x3203 / 0x3207) | 0xFF90_C80C / 0xFF90_C81C | hd_end << 16 \| hd_start (15-bit fields) |
| 10 | VD1_IF0_LUMA_Y0 / Y1 (0x3204 / 0x3208) | 0xFF90_C810 / 0xFF90_C820 | vd_end << 16 \| vd_start (13-bit fields) |
| 11 | VD1_IF0_CHROMA_X0 / X1 (0x3205 / 0x3209) | 0xFF90_C814 / 0xFF90_C824 | (hd_end >> 1) << 16 \| hd_start >> 1 |
| 12 | VD1_IF0_CHROMA_Y0 / Y1 (0x3206 / 0x320A) | 0xFF90_C818 / 0xFF90_C828 | (vd_end >> 1) << 16 \| vd_start >> 1 |
| 13 | VD1_IF0_RPT_LOOP, LUMA0/1_RPT_PAT, CHROMA0/1_RPT_PAT (0x320B..0x320F) | 0xFF90_C82C..0xFF90_C83C | 0 (8 for interlaced output) |
| 14 | VD1_IF0_LUMA_PSEL, CHROMA_PSEL (0x3210, 0x3211) | 0xFF90_C840, 0xFF90_C844 | 0 |
| 15 | VD1_IF0_RANGE_MAP_Y/CB/CR (0x321A..0x321C) | 0xFF90_C868.. | 0 |
| 16 | VPP_SC_MISC (0x1D19) | 0xFF90_7464 | **0x0007_8404**: bank lengths 4/4, VD scaler out (15), top (16), horizontal (17), vertical (18) enable |
| 17 | VPP_PIC_IN_HEIGHT (0x1D02) | 0xFF90_7408 | H |
| 18 | VPP_POSTBLEND_VD1_H_START_END (0x1D1C) | 0xFF90_7470 | hsc_start << 16 \| hsc_end (12-bit fields) |
| 19 | VPP_POSTBLEND_VD1_V_START_END (0x1D1D) | 0xFF90_7474 | vsc_start << 16 \| vsc_end |
| 20 | VPP_BLEND_VD2_H/V_START_END (0x1D1E, 0x1D1F) | 0xFF90_7478, 0xFF90_747C | Linux: hd_start << 16 \| hd_end; ((vd_end + 1) >> 1) << 16 \| vd_end |
| 21 | VPP_HSC_REGION12_STARTP (0x1D10) | 0xFF90_7440 | hsc_start (bits 11:0; 27:16 = 0) |
| 22 | VPP_HSC_REGION34_STARTP (0x1D11) | 0xFF90_7444 | hsc_start << 16 \| (hsc_end - hsc_start) |
| 23 | VPP_HSC_REGION4_ENDP (0x1D12) | 0xFF90_7448 | hsc_end - hsc_start |
| 24 | VPP_HSC_START_PHASE_STEP (0x1D13) | 0xFF90_744C | ratio_x << 6 (1.0 = 0x0100_0000) |
| 25 | VPP_HSC_REGION1/3_PHASE_SLOPE (0x1D15, 0x1D16) | 0xFF90_7454, 0xFF90_7458 | 0 |
| 26 | VPP_LINE_IN_LENGTH (0x1D01), VPP_PREBLEND_H_SIZE (0x1D20) | 0xFF90_7404, 0xFF90_7480 | hd_end - hd_start + 1 |
| 27 | VPP_VSC_REGION12_STARTP (0x1D05) | 0xFF90_7414 | 0 |
| 28 | VPP_VSC_REGION34_STARTP (0x1D06) | 0xFF90_7418 | (vsc_end - vsc_start) << 16 \| (vsc_end - vsc_start) |
| 29 | VPP_VSC_REGION4_ENDP (0x1D07) | 0xFF90_741C | vsc_end - vsc_start |
| 30 | VPP_VSC_START_PHASE_STEP (0x1D08) | 0xFF90_7420 | ratio_y << 6 |
| 31 | VPP_VSC_INI_PHASE (0x1D0E) | 0xFF90_7438 | phase << 8 |
| 32 | VPP_VSC_PHASE_CTRL (0x1D0D) | 0xFF90_7434 | 0x2400 \| repeat code |
| 33 | VPP_HSC_PHASE_CTRL (0x1D18) | 0xFF90_7460 | 0x0024_0000 |
| 34 | VPP_SCALE_COEF_IDX (0x1D03) | 0xFF90_740C | 0x42 (Linux writes this last; meaning not documented) |
| 35 | **VD1_BLEND_SRC_CTRL** (0x1DFB) | 0xFF90_77EC | **0x0001_0111** (enable: preblend and postblend source VD1, both premultiplied flags) |
| 36 | VD1_AFBCD0_MISC_CTRL (0x1A0A) | 0xFF90_6828 | 0 |

Worked example **(computed with Linux's formulas)**: 1920x1080 NV12 shown full screen at 1280x720:
ratio 0x6_0000 both ways, phase 0x60, repeat 0x24; LUMA_X0 0x077F_0000, LUMA_Y0 0x0437_0000,
CHROMA_X0 0x03BF_0000, CHROMA_Y0 0x021B_0000, FMT_W 0x0780_03C0, PIC_IN_HEIGHT 0x438,
POSTBLEND_VD1_H 0x0000_04FF, _V 0x0000_02CF, HSC_REGION34 0x0000_04FF, REGION4 0x4FF,
H/V phase step 0x0180_0000, VSC_REGION34 0x02CF_02CF, VSC_INI_PHASE 0x6000, VSC_PHASE_CTRL
0x2424, LINE_IN_LENGTH 0x780. A 1280x720 picture at 1:1: steps 0x0100_0000, phase 0.

Disable (Linux `meson_overlay_atomic_disable`, G12A): VD1_BLEND_SRC_CTRL = 0, VD2_BLEND_SRC_CTRL = 0,
VD1_IF0_GEN_REG = 0, VD2_IF0_GEN_REG = 0.

Showing video under the desktop: the desktop's OSD1 must carry per-pixel alpha (CTRL_STAT2 bit 14
clear, W0 ARGB) and be transparent (alpha 0) over the video rectangle. The OSD global alpha stays
0x100.

Colour: VD1 enters the VPP as YUV and is not converted (Linux sets no matrix for it); the OSD is
converted RGB to BT.709 limited range. Decoded BT.709 limited video therefore matches; BT.601 (SD)
or full-range content shows slightly wrong colours unless a VD matrix is programmed
(VPP_MATRIX_CTRL 0x1D5F and VPP_MATRIX_* exist; **no mainline reference for using them on SM1**).

**Alpha semantics (unresolved)**: the desktop's pixels are premultiplied. Mainline enables
"premultiplied" only for VD1 and for blend2 inside the OSD blender; the vendor kernel adds per-OSD
premultiplied bits (VIU_OSDx_MALI_UNPACK_CTRL bit 28, OSDx_BLEND_SRC_CTRL bit 16,
VIU_OSD_BLEND_CTRL1 bits 0/12), set or not depending on whether the OSD went through the blender
core **(vendor)**. Opaque and fully transparent pixels look the same either way; translucent
controls over video come out darker if the hardware treats premultiplied pixels as straight. Bench
test: a 50 % premultiplied white (0x8080_8080) over black video must give mid-grey, not quarter-grey.
**Measured** (see "The video plane on the board"): with U-Boot's blend settings OSD1 is blended as straight
alpha (the test gave the darker grey); setting OSD1_BLEND_SRC_CTRL bit 16 adds OSD1's YUV to the video
(magenta): leave it clear. A.6 ("Premultiplied OSD pixels over video") shows why, and that the
vendor's alpha divide before the matrix is the exact fix.

## A.12 Mode setting: scope assessment

What changing the resolution involves (Linux `meson_vclk.c`, `meson_venc.c`, `meson_dw_hdmi.c`,
`meson_encoder_hdmi.c`, the generic `bridge/synopsys/dw-hdmi.c`; U-Boot's compact equivalent):

| Part | What it is | Size / table-driven? |
|---|---|---|
| Video PLL and clock tree (`meson_vclk.c`) | HDMI PLL in HHI_HDMI_PLL_CNTL..CNTL7 (0xFF63_C320..0xFF63_C338): 7 words with lock polling; then three post-dividers (OD1..OD3), the VID_PLL divider (/5 for HDMI), VCLK/VCLK2 dividers and gates (HHI_VID_CLK_DIV 0x164, HHI_VID_CLK_CNTL 0x17C, CNTL2 0x194, HHI_VIID_CLK_* 0x128/0x12C, HHI_HDMI_CLK_CNTL 0x1CC) and the ENCP/HDMI-TX pixel clock selects | Table of 8 pixel clocks in Linux (54, 74.25, 148.5, 297, 594 MHz and variants) plus a generic PLL search for other clocks; about 130 regmap accesses in the file. **720p60 and 1080p60 use the same PLL frequency (2.97 GHz)** and differ only in the ODs (2/2/2 vs 1/2/2) |
| ENCP timing (`meson_venc.c`) | about 35 registers per mode (MAX_PXCNT/LNCNT, HAVON/VAVON, HSO/VSO, DE, sync) plus the DVI-encoder timing, VPU_HDMI_SETTING, mux | Linux: per-CEA-VIC tables (480i..2160p) and a generic DMT path; **U-Boot uses only the generic DMT formula (about 110 writes) for every mode** |
| HDMI TX | Amlogic TOP block (reset, clocks, HPD filter and interrupt, TMDS clock pattern), the DesignWare core (frame composer timings, AVI infoframe, colour conversion, I2C master for **EDID over DDC** at 0x7E00..), the PHY (HHI_HDMI_PHY_CNTL0/1/3/5) | PHY values in 3 bands on G12A: for pixel clocks below 297 MHz (so both 720p60 and 1080p60) CNTL0 = 0x33EB_4242, CNTL3 = 0x2AB0_FF3B, CNTL5 = 0x3; dw-hdmi.c is 3656 lines in Linux (generic, many SoCs), U-Boot's `dw_hdmi.c` 1067 |
| Hot plug | TOP STAT0 (0xFF60_8038) non-zero = connected; TOP interrupt (SPI 57) HPD rise/fall bits 1/2 in INTR_STAT (0x04) / STAT_CLR (0x05) / MASKN (0x03) | small |

Whole U-Boot implementation (VPU + VENC + VCLK + HDMI glue + canvas + plane + dw_hdmi, incl. the
1741-line register header): about 7 000 lines, of which perhaps 2 500 are what a 2-mode driver
needs. **Smallest useful subset**: U-Boot's path restricted to 74.25 and 148.5 MHz pixel clocks
(720p60, 1080p60): one PLL setting, two divider sets, one PHY band, the DMT ENCP formula, the DW
frame composer, EDID read to check the sink accepts it, HPD. Estimated 150..250 register writes
per mode switch, all re-derivable from U-Boot's code. Risks: a wrong PLL value gives no picture
and no error; the monitor's acceptance is the only feedback; the PLL lock bit and the PHY
"Calibration done" bits are the only on-chip status. Recommendation: keep U-Boot's mode (choose
the mode with U-Boot's `edid` selection or a fixed timing) until flips, cursor and video work.

## A.13 Registers worth reading at the U-Boot prompt (display)

All safe to read while U-Boot shows its picture (the VPU domain is on). Values marked "expect" are
**(computed)** for 1280x720.

| Command | Register | Expect / how to read |
|---|---|---|
| `md.l ff8000e8 2` | AO_RTI_GEN_PWR_SLEEP0, ISO0 | bit 8 clear in both (VPU on); note bits 1, 2 for Part B |
| `md.l ff63c100 1`, `md.l ff63c104 3`, `md.l ff63c134 1` | HHI_MEM_PD_REG0, HHI_VPU_MEM_PD_REG0..REG2 (REG3 is +0x10C, REG4 +0x110) | 0xFFFC_00F3 measured; VPU memory registers 0 |
| `md.l ff63c148 1` | HHI_GCLK_MPEG2 | bit 25 (vsync interrupt gate), bit 4 (HDMI APB) |
| `md.l ff63c1bc 1`, `md.l ff63c1f4 1` | HHI_VPU_CLK_CNTL, HHI_VAPBCLK_CNTL | if U-Boot applied the DT rates: VPU low 12 bits 0x100 (FCLK_DIV3 /1, gate 8), VAPB 0x4000_0101 (gate 30, FCLK_DIV4 /2) |
| `md.l ff63c1cc 1`, `md.l ff63c320 8`, `md.l ff63c3a0 6` | HHI_HDMI_CLK_CNTL, HDMI PLL CNTL..CNTL7, HDMI PHY CNTL0..5 | 0x0100 in bits 15:0; PLL lock; PHY CNTL0 0x33EB_4242, CNTL3 0x2AB0_FF3B, CNTL5 3 |
| `md.l ff909c68 2` | VPU_VIU_VENC_MUX_CTRL, VPU_HDMI_SETTING | 0xA; 0x8E (if positive syncs) |
| `md.l ff906e00 1`, `md.l ff906d5c 1` | ENCP_VIDEO_EN, ENCI_VIDEO_EN | 1, 0 |
| `md.l ff906e5c 1`, `md.l ff906eb8 1`, `md.l ff906e8c 2`, `md.l ff906e98 1`, `md.l ff906ebc 1` | ENCP MAX_PXCNT, MAX_LNCNT, HAVON_END/BEGIN, VAVON_BLINE, VAVON_ELINE | 1649, 749, 1539/260, 25, 744: the mode actually running |
| `md.l ff906db8 2` | VENC_INTCTRL, VENC_INTFLAG | 0 (vsync interrupt off); flag value tells what the interrupt status looks like |
| `md.l ff906840 1`, `md.l ff9068b4 1` | VIU_OSD1_CTRL_STAT, CTRL_STAT2 | 0x002F_F001; bit 14 and 13:6 = 0xFF set |
| `md.l ff90686c 4`, `md.l ff90684c 1` | OSD1 BLK0_CFG_W0..W3, W4 | 0x004E_8504, 0x04FF_0000, 0x02CF_0000, 0x04FF_0000; 0x02CF_0000 |
| `md.l ff9068ac 1` | VIU_OSD1_FIFO_CTRL_STAT | 0x0282_0081 |
| `md.l ff638048 3` | canvas DATAL, DATAH, ADDR | last canvas written was 0x4E: 0x0FF8_D800, 0x0005_A050, 0x0000_024E (the LUT read-back path is unverified; these are the data registers) |
| `md.l ff90e6c0 1`, `md.l ff90e700 1` | VIU_OSD_BLEND_CTRL, CTRL1 | 0x8F10_0001; CTRL1 unknown (record it) |
| `md.l ff90e6c4 2`, `md.l ff90e6ec 2` | DIN0 scopes, BLEND0/1_SIZE | 0x04FF_0000, 0x02CF_0000; 0x0500_02D0 twice (U-Boot's w << 16 order) |
| `md.l ff9077d4 2`, `md.l ff9077ec 4` | VPP_OSD1_BLD scopes; VD1/VD2/OSD1/OSD2_BLEND_SRC_CTRL | 0x4FF, 0x2CF; 0, 0, 0x0010_0300, 0x0010_0000 |
| `md.l ff907484 1`, `md.l ff907694 1`, `md.l ff907498 1` | VPP_POSTBLEND_H_SIZE, VPP_OUT_H_V_SIZE, VPP_MISC | 0x02D0_0500, 0x0500_02D0, record |
| `md.l ff907464 1`, `md.l ff90749c 1`, `md.l ff907488 1` | VPP_SC_MISC, VPP_OFIFO_SIZE, VPP_HOLD_LINES | 0x8404, 0xFFF0_1000, 0x0404 |
| `md.l ff90f580 5`, `md.l ff90f5b4 1` | VPP_WRAP_OSD1 matrix COEF00_01..COEF22, EN_CTRL | settles the COEF22 discrepancy (A.15); EN bit 0 = 1 |
| `md.l ff9068c0 1`, `md.l ff9068ec 4`, `md.l ff906990 1` | OSD2 CTRL_STAT, BLK0_CFG_W0..W4 | bit 21 and bit 0 clear (OSD2 off) |
| `md.l ff90c800 1`, `md.l ff906b80 1` | VD1_IF0_GEN_REG (G12A), AFBC_ENABLE | 0, 0 (VD1 off) |
| `md.l ff907494 1` twice in a row, `md.l ff90e6fc 1` | VPP_POSTBLEND_CURRENT_XY, VIU_OSD_BLEND_RO_CURRENT_XY | changing values = a scan position counter usable in A.7 |
| `md.b ff600000 4`, `md.b ff601001 2`, `md.b ff601005 2`, `md.l ff608038 1` | HDMI DESIGN_ID, REVISION, PRODUCT_ID0/1; FC_INHACTV0/1; FC_INVACTV0/1; TOP STAT0 | the DW core version; 1280 = 0x00, 0x05; 720 = 0xD0, 0x02; STAT0 non-zero = HPD |

## A.14 Checklist (display take-over)

1. Find the `amlogic,simple-framebuffer` node with `status = "okay"`; require `amlogic,pipeline =
   "vpu-hdmi"` (CVBS: stay on plain simple-framebuffer).
2. Never touch the VPU power domain, its resets, the VENC, the clocks or the HDMI TX.
3. Read VIU_OSD1_BLK0_CFG_W0 bits 23:16 to learn U-Boot's canvas (0x4E); read the mode size from
   the node (or VPP_OUT_H_V_SIZE).
4. Allocate a second (and third) buffer: contiguous, below 4 GiB, 64-byte stride, outside `no-map`.
5. Program one canvas per buffer (A.4, with the read-back); keep U-Boot's for the first buffer or
   replace it.
6. GIC: INTID 35, edge. Set HHI_GCLK_MPEG2 bit 25, VENC_INTCTRL = 2.
7. Handler: read VENC_INTFLAG; apply the pending flip (W0 canvas field) and cursor/video updates;
   signal completion of the previous flip.
8. Optional: ARGB with alpha (CTRL_STAT2 bit 14 clear) when the video plane is in use.
9. VD1 (A.11) once Part B produces pictures; OSD2 cursor (A.10) after bench experiments.
10. On shutdown/reboot: leave OSD1 pointing at a buffer that stays valid (or at U-Boot's region)
    and disable VD1; the firmware's next U-Boot reinitialises everything anyway.

## A.15 Most likely mistakes (black screen, wrong colours, torn or shifted picture)

- **Powering off or resetting the VPU domain** (or letting a generic "unused power domain" pass do
  it): instant black screen; recovery needs the full mode set.
- **Canvas written with the byte address instead of address >> 3**, or stride in bytes instead of
  8-byte units, or the high stride bits forgotten in DATAH: garbage or a skewed picture.
- **Canvas write without the read-back, or two CPUs writing the LUT at once**: the wrong entry gets
  the data.
- Changing the canvas or W0 outside the vsync handler: a torn frame (one seam); a late handler (vsync
  interrupt masked too long) does the same.
- Not cleaning the CPU cache before a flip: stale tiles, typically 64-byte streaks.
- Clearing CTRL_STAT2 bit 14 while the buffer's alpha bytes are 0 (an XRGB buffer): the whole desktop
  goes transparent and shows the black VPP background.
- Writing the global alpha as 0xFF00 or 0x1FF: wrong field (9 bits at 20:12, 0x100 opaque).
- Using the GXBB/GXL register numbers for VD1 on SM1 (missing the 0x17B0 offset): VD1 never appears
  and the writes land in other VIU registers.
- VD1 canvases without byte swap 64: green/purple stripes and byte-shuffled luma.
- NV12 chroma canvas height H instead of H/2 (harmless) or stride halved (wrong): colour smeared to
  the left half.
- VIU_OSD_BLEND_BLEND0/1_SIZE order: U-Boot writes width << 16 | height, Linux and the vendor kernel
  height << 16 | width. The picture works with U-Boot's value (OSD1 bypasses the blender core,
  bit 26); the order matters once OSD2 goes through the blender. Read it at the prompt (A.13).
- VPP_WRAP_OSD1_MATRIX_COEF22: Linux writes the coefficient in bits 12:0, U-Boot in bits 28:16. One
  of them leaves that coefficient 0, which would tint the OSD; the prompt read settles which. A
  driver that does not reprogram the matrix inherits U-Boot's.
- Assuming the OSD blends premultiplied pixels correctly over video (A.11).
- **Read-modify-writing VIU_OSD1_CTRL_STAT in the vertical-sync interrupt** (measured on the
  bench): bit 21 reads 0 there, so the write switches OSD1 off (the desktop disappears behind the
  VPP background). Compute the word from a value read in thread context.

# Part B: hardware video decoding (Amlogic VDEC, Linux staging `meson/vdec`)

## B.1 What the decoder is

| Item | Facts |
|---|---|
| DT node | `vdec: video-decoder@ff620000`, SM1 `compatible = "amlogic,sm1-vdec"` (G12A: `"amlogic,g12a-vdec"`); `reg` 0xFF62_0000/0x1_0000 "dos", 0xFFD0_E180/0xE4 "esparser"; interrupts SPI 44 "vdec" and SPI 32 "esparser", both edge rising; `amlogic,ao-sysctrl = <&rti>` (power bits); `amlogic,canvas = <&canvas>`; clocks "dos_parser" CLKID_PARSER (HHI_GCLK_MPEG1 bit 25), "dos" CLKID_DOS (HHI_GCLK_MPEG0 bit 1), "vdec_1" CLKID_VDEC_1, "vdec_hevc" CLKID_VDEC_HEVC, "vdec_hevcf" CLKID_VDEC_HEVCF; `resets = <&reset RESET_PARSER>` (id 40) "esparser". No `power-domains`: the driver switches its own AO bits |
| DOS | one register space for several decoder cores: **VDEC_1** (an AMRISC microcontroller plus fixed-function blocks: MPEG-1/2/4, H.263, H.264, MJPEG, VC-1 per the driver's header), **VDEC_HEVC** (HEVC and VP9, with an "MMU" for compressed reference frames), and the HCODEC encoder (not used by Linux). The AMRISC runs Amlogic's closed firmware; the host talks to it through "AV_SCRATCH" registers and a mailbox interrupt |
| ESPARSER | a DMA engine that fetches compressed packets from DRAM, searches start codes and writes the stream into the core's ring buffer ("VIFIFO"); its interrupt reports that a packet was consumed |
| Canvases | the decoder writes pictures through canvas indices (A.4), two per NV12 picture |

Codecs Linux offers on SM1 (`vdec_platform.c`, `vdec_formats_sm1`):

| Codec | Core | Firmware | Buffers min/max | Max size | Output |
|---|---|---|---|---|---|
| VP9 | VDEC_HEVC | `meson/vdec/sm1_vp9_mmu.bin` | 16 / 24 | 3840x2160 | NV12 |
| **H.264** | **VDEC_1** | **`meson/vdec/g12a_h264.bin`** | 2 / 24 | 3840x2160 | NV12 |
| MPEG-1, MPEG-2 | VDEC_1 | `meson/vdec/gxl_mpeg12.bin` | 8 / 8 | 1920x1080 | NV12, YUV420 |

No HEVC in mainline although `sm1_hevc_mmu.bin` is in linux-firmware (no `codec_hevc.c` in staging).

Power (`vdec_1.c`, `vdec_hevc.c`, SM1 branches): AO_RTI_GEN_PWR_SLEEP0 (0xFF80_00E8) and
AO_RTI_GEN_PWR_ISO0 (0xFF80_00EC) **bit 1 = VDEC_1, bit 2 = HEVC** (G12A uses bits 3:2 and 7:6
instead); memories DOS_MEM_PD_VDEC (DOS + 0xFCC0) and DOS_MEM_PD_HEVC (+0xFCCC), 0 = on.

Clock (`g12a.c`): HHI_VDEC_CLK_CNTL (0xFF63_C1E0): VDEC_1 mux bits 11:9 (0 FCLK_DIV2P5 800 MHz,
1 FCLK_DIV3 666.7 MHz, 2 FCLK_DIV4, 3 FCLK_DIV5, 4 FCLK_DIV7, 5 HIFI PLL, 6 GP0 PLL), divider bits
6:0 (rate = parent / (n + 1)), gate bit 8. Linux asks for 666 666 666 Hz: **mux 1, divider 0, gate
1 = bits 11:0 = 0x300 (computed)**. HEVC: HHI_VDEC2_CLK_CNTL (0xFF63_C1E4) "hevcf" in bits 11:0,
"hevc" mux 27:25, divider 22:16, gate 24.

## B.2 Firmware

| File | Size | Use on SM1 |
|---|---|---|
| `meson/vdec/g12a_h264.bin` | **36 864 bytes** (= 16 384 + 20 480) | H.264 (the "g12a" file serves SM1; there is no `sm1_h264.bin`) |
| `meson/vdec/gxl_mpeg12.bin` | 16 384 | MPEG-1/2 |
| `meson/vdec/sm1_vp9_mmu.bin` | 16 384 | VP9 |
| `meson/vdec/sm1_hevc_mmu.bin` | 16 384 | HEVC (no mainline user) |

(Sizes from the linux-firmware tree listing; the files were added 2019-05-13 and last changed
2020-02-03, "amlogic: update video decoder firmwares".)

Layout of the H.264 file (`vdec_1.c` `MC_SIZE` = 4096 x 4, `codec_h264.c` `SIZE_EXT_FW` = 20 KiB):
bytes 0..16 383 = the AMRISC instruction memory image, loaded by DMA; bytes 16 384..36 863 = an
"extended firmware" that stays in DRAM for the whole session and whose address is given to the
running firmware in AV_SCRATCH_G.

Load sequence (`vdec_1_load_firmware`; the core is powered and clocked, B.3 steps 1..10):

1. Copy bytes 0..16 383 to a 16 KiB physically contiguous DMA buffer; clean it to PoC.
2. MPSR (DOS + 0x0C04, 0xFF62_0C04) = 0, CPSR (+0x0C84) = 0 (both processors stopped).
3. MDEC_PIC_DC_CTRL (+0x2638) RMW clear bit 31.
4. IMEM_DMA_ADR (+0x0D04) = buffer address; IMEM_DMA_COUNT (+0x0D08) = 4096 (32-bit words);
   IMEM_DMA_CTRL (+0x0D00) = **0x0007_8000** (bit 15 start/busy, bits 18:16 = 7, meaning not
   documented).
5. Wait until IMEM_DMA_CTRL bit 15 reads 0 (Linux spins at most 1000 reads, then reports a failed firmware
   load). The 16 KiB buffer can be freed afterwards.
6. Copy bytes 16 384..36 863 to a 20 KiB contiguous buffer that lives until the session stops
   (`codec_h264_load_extended_firmware`); clean it to PoC.

Licence (`LICENSES/LICENSE.amlogic_vdec` in linux-firmware; `WHENCE`: "Licence: Redistributable",
SPDX `LicenseRef-LICENSE.amlogic_vdec`): Amlogic grants permission to use and redistribute the
files "for the use with devices containing Amlogic chipsets", but not as part of the Linux kernel
or in any other form that would require the files themselves to be covered by the GPL or LGPL; the
files come without any warranty. **Redistribution of the unmodified binaries is permitted, for use
with Amlogic-based devices, outside the kernel image.** The licence grants no right to modify them
(keep them byte-identical) and says nothing about attribution beyond keeping the licence with them.
RustPi's use (loaded at run time by its own kernel from the system image, MIT-licensed code that
does not make the files GPL-covered) fits these terms.

What the RustPi equivalent of `firmware/rpi3/` would contain (for example `firmware/amlogic/`):
`meson/vdec/g12a_h264.bin` (and later `gxl_mpeg12.bin`, `sm1_vp9_mmu.bin`) unmodified; a copy of
`LICENSE.amlogic_vdec`; a `README.md` table like the Pi's (file, what, source pinned to a
linux-firmware tag, for example the `20261124` tag already pinned for the Pi, plus the
WHENCE entry), a `fetch.sh` that downloads from the pinned tag and warns on size changes, and
`SHA256SUMS` (compute them when committing; not computed here); the files go into the system image
at `/lib/firmware/meson/vdec/`. CLAUDE.md rule 1 names only the Raspberry Pi files: adding these
needs that rule extended in the same change.

## B.3 The H.264 decode flow, literal sequence

From `vdec.c` (`vdec_start_streaming`, `vdec_poweron`, `vdec_poweroff`, `vdec_decoder_cmd`),
`vdec_1.c`, `esparser.c`, `codec_h264.c`, `vdec_helpers.c`. DOS offsets are added to 0xFF62_0000,
parser offsets to 0xFFD0_E180.

### Session start

1. Allocate the **VIFIFO**: 16 MiB contiguous (`SIZE_VIFIFO`; a smaller ring is plausible but untested, B.9).
2. Clock gates on: HHI_GCLK_MPEG1 bit 25 (parser), HHI_GCLK_MPEG0 bit 1 (DOS) (both read 1 at the
   prompt on the bench: every MPEG0/1 gate was on).
3. VDEC_1 clock: HHI_VDEC_CLK_CNTL bits 11:0 = 0x300 (666.7 MHz), gate bit 8 last.
4. Power: AO_RTI_GEN_PWR_SLEEP0 RMW clear bit 1; wait 10..20 us.
5. DOS_SW_RESET0 (+0xFC00) = 0xFFFF_FFFC, then 0.
6. DOS_GCLK_EN0 (+0xFC04) = 0x3FF.
7. DOS_MEM_PD_VDEC (+0xFCC0) = 0 (memories on).
8. AO_RTI_GEN_PWR_ISO0 RMW clear bit 1 (isolation off).
9. DOS_VDEC_MCRCC_STALL_CTRL (+0xFD00) = 0.
10. GCLK_EN (+0x260C) = 0x3FF; MDEC_PIC_DC_CTRL (+0x2638) RMW clear bit 31.
11. VIFIFO in the VLD (`vdec_1_stbuf_power_up`): VLD_MEM_VIFIFO_CONTROL (+0x3110) = 0;
    VLD_MEM_VIFIFO_WRAP_COUNT (+0x3144) = 0; POWER_CTL_VLD (+0x3020) = 0x10 (bit 4);
    START_PTR (+0x3100) = CURR_PTR (+0x3104) = vififo; END_PTR (+0x3108) = vififo + size - 8;
    CONTROL bit 0 set then cleared; BUF_CNTL (+0x3120) = 2 (manual); WP (+0x3114) = vififo;
    BUF_CNTL bit 0 set then cleared; CONTROL |= 0x0011_0406 (level count 0x11 in 23:16, fill on
    level bit 10, empty enable bit 2, fill enable bit 1).
12. Firmware load (B.2 steps 1..6).
13. Codec start (`codec_h264_start`): allocate the **workspace**, 0x1E_E000 bytes (1.93 MiB)
    contiguous, and an 8 KiB SEI buffer (Linux's allocations are zeroed; zero them too).
    POWER_CTL_VLD |= bits 9 and 6. ws_off = workspace - **0x0100_0000** (Linux: the firmware
    adds this offset, so the host subtracts it). AV_SCRATCH_1 (+0x2704) =
    ws_off; AV_SCRATCH_G (+0x2740) = extended-firmware address; AV_SCRATCH_I (+0x2748) = SEI address
    - ws_off. AV_SCRATCH_F (+0x273C) = (AV_SCRATCH_F & 0xFFFF_FFC3) | 0x90 (Linux calls it enabling error correction).
    MDEC_PIC_DC_THRESH (+0x26E0) = 0x4040_38AA.
14. Interrupt: ASSIST_MBOX1_CLR_REG (+0x01D4) = 1; ASSIST_MBOX1_MASK (+0x01D8) = 1. GIC INTID 76,
    edge.
15. NV12 output: MDEC_PIC_DC_CTRL |= bit 17 (2-plane output).
16. **Start the firmware: MPSR = 1**; wait 10..20 us (to let the firmware settle).
17. Parser (`esparser_power_up`): pulse reset RESET_PARSER (write bit 8 to 0xFFD0_1008);
    PARSER_CONFIG (+0x14) = 0x000A_1010 (empty count 10 in 19:16, ES write cycle 1 in 12, fetch
    cycle 16 in 7:0); PFIFO_RD_PTR (+0x1C) = PFIFO_WR_PTR (+0x18) = 0; PARSER_SEARCH_PATTERN (+0x24)
    = 0x0000_0100; PARSER_SEARCH_MASK (+0x28) = 0xFFFF_FF00; PARSER_CONFIG = 0x000A_1810 (adds
    start-code width 24 bits, 2 << 10); PARSER_CONTROL (+0x00) = 0x3 (search, start);
    PARSER_VIDEO_START_PTR (+0x80) = vififo; PARSER_VIDEO_END_PTR (+0x84) = vififo + size - 8;
    PARSER_ES_CONTROL (+0x5C) RMW clear bit 0; then (`vdec_1_conf_esparser`) DOS_GEN_CTRL0
    (+0xFC08) = 0, VLD_MEM_VIFIFO_BUF_CNTL = 1 then bit 0 cleared; PARSER_INT_STATUS (+0x30) =
    0xFFFF; PARSER_INT_ENABLE (+0x2C) = 0x100 (host interrupt). GIC INTID 64, edge.

### Feeding the stream (`esparser_queue`, `esparser_write_data`)

- Format: **H.264 Annex B** (start codes); an MP4's `avcC` samples must be converted and the SPS/PPS
  sent in-band first (`vibe-mp4` already converts).
- Each packet sits in a physically contiguous buffer (Linux: 1 MiB per input buffer by default)
  with room for: the payload; zero padding up to **4 KiB** when shorter (Linux: without it the
  decoder raises no interrupt; `ESPARSER_MIN_PACKET_SIZE`); then **512 bytes** of zeros starting with 00 00 01 FF (the start code that makes the
  parser raise its interrupt). Clean the buffer to PoC.
- Space check first: free = 16 MiB - (VLD_MEM_VIFIFO_LEVEL (+0x311C) + PARSER_VIDEO_HOLE (+0x90) +
  6 KiB internal FIFO); wait (for a picture to be consumed) when the packet does not fit.
- Record the stream offset for timestamps: PARSER_VIDEO_WP (+0x88) - vififo, plus wraps x 16 MiB.
- Write: PFIFO_RD_PTR = 0, PFIFO_WR_PTR = 0; PARSER_CONTROL = 0x20 | 0x2 | 0x1 | (len << 8) where
  len = payload + padding; PARSER_FETCH_ADDR (+0x04) = buffer address; PARSER_FETCH_CMD (+0x08) =
  (7 << 27) | (len + 512).
- Wait for the parser interrupt: read PARSER_INT_STATUS, write the value back (clear); bit 0
  (start code found) = packet consumed: PFIFO_RD_PTR = PFIFO_WR_PTR = 0. Linux gives up after
  200 ms, then writes PARSER_FETCH_CMD = 0 and drops the packet. **One packet at a time.**

### The firmware protocol (`codec_h264_isr`, `codec_h264_threaded_isr`)

Interrupt (INTID 76): write ASSIST_MBOX1_CLR_REG = 1, then read AV_SCRATCH_0 (+0x2700); the command
is bits 7:0:

| Command | Meaning | What the host does |
|---|---|---|
| 1 SRC_CHANGE | parameter sets parsed | AV_SCRATCH_1: bits 7:0 = width in macroblocks, 23:8 = total macroblocks (height = total / width), 30:24 = max reference frames - 1; AV_SCRATCH_6: bits 7:0 crop bottom, 23:16 crop right (picture = mb x 16 - crop); AV_SCRATCH_2/3: aspect ratio. Needs max_refs + 5 output pictures (at most 24). Then the **resume** step below. **Do not clear AV_SCRATCH_0** for this command: writing the configuration word is the answer |
| 2 FRAMES_READY | pictures decoded | n = bits 15:8. For i in 0..n: status = AV_SCRATCH_1 + 4i: bits 4:0 = picture index (into the ANC table), 7:5 = structure (5 top-bottom, 6 bottom-top: interlaced), bit 9 = decoded with errors, 31:16 = low half of the stream offset; high half = AV_SCRATCH_A + 4 x (i / 2), bits 31:16 for odd i, bits 15:0 for even i (shifted up 16). AV_SCRATCH_D = error count (write 0 after reading). Then AV_SCRATCH_0 = 0 |
| 6 FATAL_ERROR | | abort the session |
| 7 / 8 BAD_WIDTH / BAD_HEIGHT | unsupported size, (AV_SCRATCH_1 + 1) x 16 | abort |
| 0, 9 | ignored by Linux | AV_SCRATCH_0 = 0 for 9 |

After every command: if AV_SCRATCH_J (+0x274C) bit 15 (SEI data ready) is set, write 0 to it.

**Resume** (`codec_h264_resume`, also used when the size did not change):

1. For each output picture k (0 <= k < count <= 24): two canvases (A.4): luma at Y_k, stride
   ALIGN(W, 32), height ALIGN(H, 32), endian 7; chroma at UV_k, same stride, height ALIGN(H, 32) /
   2, endian 7. ANC0_CANVAS_ADDR + 4k (+0x2640 + 4k, up to +0x269C) = uv << 16 | uv << 8 | y.
2. Reference motion vectors: size = ALIGN(mb_w, 4) x ALIGN(mb_h, 4) x 96 x max_refs, one
   contiguous buffer; AV_SCRATCH_1 = its address; AV_SCRATCH_4 (+0x2710) = address + size.
3. AV_SCRATCH_0 = max_refs << 24 | count << 16 | (max_refs - 1) << 8.

### Output pictures, recycling, timestamps

- Pictures are NV12, standard layout in memory (thanks to the canvas swap): luma ALIGN(W,32) x
  ALIGN(H,32) bytes, chroma half that; Linux sizes each luma plane up to 64 KiB.
- The firmware owns every picture until the host returns it. **Recycle**: when picture k is no
  longer displayed, if AV_SCRATCH_7 (+0x271C) reads 0 write k + 1 there, else if AV_SCRATCH_8
  (+0x2720) reads 0 write k + 1 there, else try again later. Linux retries from a thread every
  5..10 ms; RustPi should retry on the next decoder interrupt or vsync instead (no polling).
- Timestamps: the firmware reports a stream offset per picture; Linux matches it to the last
  packet whose recorded offset is not greater, and drops records unmatched after 32 lookups. The
  firmware reports pictures in output (display) order **(inference: Linux numbers them in report
  order)**.
- A picture with the error bit was decoded with artefacts (a damaged stream); show it or drop it.

### End of stream, stop, errors

- **Drain**: H.264 has no drain command; Linux feeds a 4 KiB packet holding a complete 16x16
  encoded stream (SEI, SPS, PPS, one IDR) through the parser (its comment knows no alternative) and
  waits until no decoder interrupt came for **50 ms**. RustPi needs its own such
  stream (Linux's bytes are x264 output in GPL source: do not copy them); a hand-written SPS + PPS +
  IDR slice with one I_PCM macroblock is a small, fully specified alternative **(suggestion,
  untested)**.
- **Stop** (`vdec_1_stop`): MPSR = 0; CPSR = 0; ASSIST_MBOX1_MASK = 0; DOS_SW_RESET0 = 0x1800 (bits
  12, 11) then 0, then read it back; AO_RTI_GEN_PWR_ISO0 RMW set bit 1; DOS_MEM_PD_VDEC =
  0xFFFF_FFFF; AO_RTI_GEN_PWR_SLEEP0 RMW set bit 1; free workspace, extended firmware, reference
  MV and SEI buffers; VDEC_1 clock gate off; then DOS and parser gates off; free the canvases.
- **Recovery** from a fatal error, a bad size or a stall: full stop and start (the firmware is
  reloaded each time). A resolution change mid-stream arrives as a new SRC_CHANGE: same size and
  enough pictures = resume, else stop, reallocate, start.

## B.4 Memory: sizes and contiguity (each line is one physically contiguous block)

| Buffer | 720p (1280x720) | 1080p (1920x1080) | Alignment / limits |
|---|---|---|---|
| VIFIFO (stream ring) | 16 MiB | 16 MiB | Linux's size; 8-byte granularity at the end pointer |
| Workspace | 0x1E_E000 (1.93 MiB) | same | below 4 GiB; Linux allocations are page aligned; placing it above 16 MiB avoids a negative ws_off **(inference)** |
| SEI | 8 KiB | 8 KiB | |
| Extended firmware | 20 KiB | 20 KiB | lives for the session |
| Microcode DMA | 16 KiB | 16 KiB | only during the load |
| Reference MVs | 80 x 48 MB x 96 = 368 640 B per reference: 1.41 MiB at 4 refs, 5.63 MiB at 16 | 120 x 68 x 96 = 783 360 B per reference: 2.99 MiB at 4, 11.95 MiB at 16 | max_refs comes from the stream |
| Picture luma (each) | 1280 x 736 = 942 080 B (Linux: 960 KiB) | 1920 x 1088 = 2 088 960 B (Linux: 2 MiB) | canvas stride 8-byte, Linux 32-pixel aligned |
| Picture chroma (each) | 471 040 B | 1 044 480 B | |
| Pictures in flight | max_refs + 5 (9 for 4 refs): 12.6 MiB | 9 x 3 MiB = 27 MiB | at most 24 |

Largest single block: the **16 MiB VIFIFO** as Linux sizes it; after that the reference-MV buffer
(up to 12 MiB at 1080p with 16 references), then 2 MiB per luma plane. All addresses below 4 GiB
(32-bit registers; RAM ends at 0xF500_0000 anyway). DMA is not cache-coherent: clean input packets
before the parser reads them; never let dirty lines over the workspace, MV and picture buffers be
evicted onto data the decoder wrote (zero, clean and invalidate them once at allocation, then do
not touch them from the CPU, or map them non-cacheable); invalidate a picture before the CPU reads
it (only the software fallback path does).

## B.5 Limits and the other codecs (scope)

- H.264 on VDEC_1 with `g12a_h264.bin`: Linux's table allows up to 3840x2160 and 2..24 output
  buffers; the firmware rejects other sizes itself (commands 7/8). Profile and level limits are not
  stated anywhere in the driver **(unverified)**. 10-bit (High 10) is not handled: the output path is
  8-bit NV12 only **(inference)**. Interlaced streams decode (pictures flagged top-bottom /
  bottom-top as two fields interleaved in one frame); nothing deinterlaces them for display.
- What staging does not do (its TODO and code): it follows an older V4L2 stateful-decoder draft;
  MPEG-1/2 have no dynamic resolution change; recycling is polled; no HEVC.
- **VP9** (SM1, VDEC_HEVC, `sm1_vp9_mmu.bin`): `codec_vp9.c` 2 170 lines plus `codec_hevc_common.c`
  and `vdec_hevc.c` (HEVC core power bit 2, its own IMEM DMA registers, the "MMU" for compressed
  references, a 16-byte Amlogic header inserted before every VP9 frame by the host); feasible after
  H.264 works, about three times the work.
- **HEVC**: firmware present, no open driver to learn from: out of scope.

## B.6 Registers worth reading at the U-Boot prompt (decoder)

**Read the power and clock bits first; do not read DOS (0xFF62_xxxx) while the VDEC_1 domain is off
or the DOS gate is off: an access to a powered-down block may hang the bus (unverified, but the
usual behaviour on this SoC family).**

| Command | Register | Expect |
|---|---|---|
| `md.l ff8000e8 2` | AO_RTI_GEN_PWR_SLEEP0, ISO0 | bits 1, 2 set = VDEC_1, HEVC off and isolated (expected at hand-over; U-Boot has no decoder driver) |
| `md.l ff63c140 2` | HHI_GCLK_MPEG0, MPEG1 | bit 1 (DOS) and bit 25 (parser): measured 0xFFFF_FFFF both |
| `md.l ff63c1e0 2` | HHI_VDEC_CLK_CNTL, HHI_VDEC2_CLK_CNTL | gate bits 8 / 24 probably 0 |
| `md.l ffd01084 1` | reset level word for ids 32..63 | bit 8 (PARSER) = 1 released |
| `md.l ffd0e180 1`, `md.l ffd0e1b0 1` | PARSER_CONTROL, PARSER_INT_STATUS | readable even with VDEC off (CBUS) **(unverified)**; record |
| only if SLEEP0 bit 1 = 0: `md.l ff620c04 1`, `md.l ff62fcc0 1` | MPSR, DOS_MEM_PD_VDEC | 0, 0xFFFF_FFFF |

## B.7 Checklist (H.264)

1. Firmware file present in the image, size 36 864, SHA-256 matches the pinned value.
2. Contiguous allocations succeed (VIFIFO 16 MiB, workspace, MV, pictures), all below 4 GiB.
3. Gates, clock 0x300, power bit 1, reset/isolation order exactly as B.3 steps 2..10.
4. IMEM DMA completes (bit 15 clears).
5. MPSR = 1 and the parser configured; GIC INTIDs 64 and 76 edge-triggered and enabled.
6. First packet (SPS + PPS + IDR) padded to 4 KiB with the 00 00 01 FF tail: parser interrupt
   within 200 ms.
7. SRC_CHANGE arrives with plausible macroblock counts; canvases and ANC registers written;
   configuration word written to AV_SCRATCH_0.
8. FRAMES_READY delivers pictures; show one on VD1 with the same canvases (zero copy).
9. Pictures are recycled through AV_SCRATCH_7/8; decoding continues past max_refs + 5 pictures.
10. Drain with the EOS stream, stop sequence, decoder powered off afterwards.

## B.8 Most likely failure modes

- **The decoder never interrupts**: packets shorter than 4 KiB without padding; the 00 00 01 FF
  tail missing or not covered by the fetch length (len + 512); input buffer not cleaned (parser
  reads stale bytes); AVCC (length-prefixed) data instead of Annex B; MPSR never set; the mailbox
  mask not enabled; firmware DMA never completed (wrong address, cache not cleaned); the GIC line
  configured level instead of edge; the VDEC_1 clock gate off.
- **Parser interrupt but nothing else**: VIFIFO pointers inconsistent between the parser
  (VIDEO_START/END) and the VLD (START/END/WP), or the BUF_CNTL/CONTROL pulses skipped; ES_CONTROL
  bit 0 left set.
- **Green or scrambled pictures**: canvases without endian 7; stride not ALIGN(W, 32); chroma canvas
  pointing at the wrong plane; canvas indices overlapping the display's; pictures read by the CPU
  without invalidation; MDEC_PIC_DC_CTRL bit 17 (NV12) not set.
- **Stall after some frames**: pictures not recycled (AV_SCRATCH_7/8 never written) or recycled
  while still displayed; fewer than max_refs + 5 pictures; VIFIFO free-space check wrong (writing
  over unconsumed data); reference-MV buffer too small for the stream's max_refs; the extended
  firmware buffer freed or reused.
- **Wrong timing / order**: offsets not accumulated across VIFIFO wraps.
- **Corrupted memory elsewhere**: workspace offset arithmetic (the 0x0100_0000 subtraction) wrong,
  so the firmware writes outside the workspace.

## B.9 Where the Linux driver records experiment rather than specification (paraphrased)

- The 0x0100_0000 offset that the firmware adds to the workspace address.
- The 4 KiB minimum packet size without which no interrupt comes.
- The end-of-stream trick (a complete tiny encoded picture); no alternative known.
- AV_SCRATCH_8 working like AV_SCRATCH_7 for recycling.
- The 6 KiB internal FIFO counted in the free-space estimate.
- 50 ms without an interrupt taken as inactive before stopping.
- The 10..20 us waits after power-on and after starting the firmware.
- The error-correction bits 4 and 7 in AV_SCRATCH_F, and MDEC_PIC_DC_THRESH = 0x4040_38AA (values
  without explanation).
- The 16 MiB VIFIFO size.

# Part C: the Mali-G31 GPU (scope assessment)

| Item | Facts (`meson-g12-common.dtsi`, `panfrost_drv.c`, `panfrost_gpu.c`, `g12a.c`) |
|---|---|
| Node | `mali: gpu@ffe40000`, `compatible = "amlogic,meson-g12a-mali", "arm,mali-bifrost"`, `reg` 0xFFE4_0000/0x4_0000 |
| Interrupts | SPI 162 "job", SPI 161 "mmu", SPI 160 "gpu", level high (INTID 194, 193, 192) |
| Clock | CLKID_MALI: HHI_MALI_CLK_CNTL (0xFF63_C1B0), two identical halves (mux 11:9 / 27:25 from xtal, GP0, HIFI, FCLK_DIV2P5, DIV3, DIV4, DIV5, DIV7; divider 6:0 / 22:16; gate 8 / 24) and a glitch-free select in bit 31 |
| Resets | RESET_DVALIN_CAPB3 (20), RESET_DVALIN (78) |
| Power domain | none in the SM1 tree (the GPU powers its cores itself through its own PWRON registers) |
| Operating points | 125, 250, 285.7, 400, 500, 666.7, 800 MHz, all at 0.8 V (no voltage scaling needed) |
| Panfrost specifics | model "g31" (product 0x7003 in Panfrost's table, revision r1p0 quirks); Amlogic quirk: write GPU_PWR_KEY (0x50) = 0x2968_A819 then GPU_PWR_OVERRIDE1 (0x58) = 0xFFF \| 0x20 << 16 (Linux: undocumented bits these Amlogic integrations need to work) |

What a from-scratch 3D driver needs at minimum:

- **Kernel side** (Linux Panfrost: 7 758 lines in `drivers/gpu/drm/panfrost/`, of which job manager
  1 240, MMU 997, GPU/power 574, device 681, GEM 784): power-up of L2 and shader cores, the job
  manager (job slots, job chains, interrupts, timeouts, reset), the GPU MMU (LPAE-like page tables per
  address space, AS_TRANSTAB/MEMATTR, flush and lock commands, fault handling), buffer management
  with cache maintenance. A minimal single-process version is perhaps 2 000..3 000 lines.
- **User side** (Mesa, `src/panfrost/`, counted 2026-12-10): job and descriptor formats for Bifrost
  come from `genxml/v7.xml` (1 454 lines of XML describing every structure, plus `genxml` tooling,
  about 32 000 lines across all generations); the **Bifrost shader compiler** about 34 000 lines
  (`compiler/bifrost` without Valhall and tests) plus the 9 425-line `ISA.xml`, built on Mesa's NIR
  intermediate representation and a GLSL front end (shared with all Mesa drivers, not counted,
  far larger); the command-stream library `lib/` 22 000 lines; the Gallium driver itself
  (`src/gallium/drivers/panfrost`, not counted). Bifrost instructions come in clauses with
  scheduling, register-port and constant-slot constraints; hand-assembling them without the ISA
  description is not realistic.
- **Realistic short of that**: nothing useful for general 3D. The one narrow possibility is a fixed
  set of hand-assembled shaders (a textured quad with alpha blending, the operation a compositor
  needs) emitted from a host-side tool built on the published ISA description, plus a minimal job
  manager and MMU; that is weeks of reverse-engineering-grade work for something the CPU and the VPU
  planes (OSD1 + OSD2 + VD1 with its scaler) already cover. Recommendation: do not start it.

# Measured on a BPI-M2 Pro (2026-12-10, at the prompt of U-Boot 2024.07 from Armbian, HDMI 1280x720)

Read with `md.l` / `md.b` while U-Boot showed its picture. Where these differ from the computed
values above, these are right for this board and boot chain.

| Register | Read | Against A.13 |
|---|---|---|
| AO_RTI_GEN_PWR_SLEEP0 / ISO0 (0xFF80_00E8) | 0xFFFF_FEFF both | bit 8 clear (VPU on); bits 1 and 2 set: both decoder cores off |
| HHI_MEM_PD_REG0; VPU_MEM_PD_REG0..2; +0x134 | 0xFFFC_00F3; 0, 0, 0; 0 | as expected |
| HHI_GCLK_MPEG2 (0xFF63_C148) | 0xFFFF_FFFF | bit 25 already set |
| HHI_VPU_CLK_CNTL / HHI_VAPBCLK_CNTL / HHI_HDMI_CLK_CNTL | 0x100 / 0x4000_0101 / 0x100 | as computed: U-Boot applies the device tree's rates |
| HDMI PLL CNTL..CNTL7 (0xFF63_C320) | 0xDB06_04F7, 0, 0, 0x6A68_5C00, 0x1155_1293, 0x3927_2000, 0x5554_0000, 0xE000_000F | |
| HDMI PHY CNTL0..5 (0xFF63_C3A0) | 0x33EB_4242, 0x0390_000E, 1, 0x2AB0_FF3B, 0, 3 | as computed |
| VPU_VIU_VENC_MUX_CTRL / VPU_HDMI_SETTING | 0xA / 0x8E | as computed |
| ENCP_VIDEO_EN / ENCI_VIDEO_EN | 1 / 0 | |
| ENCP MAX_PXCNT, MAX_LNCNT, HAVON_END/BEGIN, VAVON_BLINE/ELINE | 1649, 749, 1539/260, 25/744 | CEA 720p60 |
| VENC_INTCTRL / VENC_INTFLAG | 0 / 0x307 (the same on three reads) | interrupt off; reading the flag register does not change it while the interrupt is off |
| VIU_OSD1_CTRL_STAT / CTRL_STAT2 | **0x052F_F001** / 0x00EE_7FC0 | computed 0x002F_F001: bits 26 and 24 also read as set |
| OSD1 BLK0_CFG_W0..W3, W4 | 0x004E_8504, 0x04FF_0000, 0x02CF_0000, 0x04FF_0000, 0x02CF_0000 | exactly as computed (canvas 0x4E) |
| VIU_OSD1_FIFO_CTRL_STAT | 0x0282_0081 | |
| Canvas DATAL / DATAH / ADDR (0xFF63_8048) | 0x0FF8_D800 / 0x0005_A050 / **0x0000_004E** | address field x 8 = 0x7FC6_C000, the framebuffer; ADDR reads back without the write-enable bit |
| VIU_OSD_BLEND_CTRL / CTRL1 | 0x8F10_0001 / 0 | |
| DIN0 scopes; BLEND0/1_SIZE | 0x04FF_0000, 0x02CF_0000; 0x0500_02D0 twice | U-Boot's field order |
| VPP_OSD1_BLD scopes; VD1/VD2/OSD1/OSD2_BLEND_SRC_CTRL | 0x4FF, 0x2CF; 0, 0, 0x0010_0300, 0x0010_0000 | |
| VPP_POSTBLEND_H_SIZE / VPP_OUT_H_V_SIZE / VPP_MISC | 0x02D0_0500 / 0x0500_02D0 / 0x480 | |
| VPP_SC_MISC / VPP_OFIFO_SIZE / VPP_HOLD_LINES | 0x8404 / 0xFFF0_1000 / 0x404 | |
| VPP_WRAP_OSD1 matrix COEF00_01, 02_10, 11_12, 20_21, **COEF22** (0xFF90_F580) | 0x00BA_0273, 0x003F_1F9A, 0x1EA8_01C0, 0x01C0_1E6A, **0** | **U-Boot leaves the last coefficient 0** (A.15's discrepancy is settled: the red-difference row lacks its blue term, a slight tint). A driver should write the full matrix |
| matrix EN_CTRL | 1 | |
| OSD2 CTRL_STAT; BLK0_CFG_W0..W3; W4 | 0x8010_0000; 0, 0, 0, 0; 0 | OSD2 off |
| VD1_IF0_GEN_REG (0xFF90_C800) / AFBC_ENABLE | 0x0024_0000 / 0 | VD1 off (bit 0 clear), two other bits set |
| VPP_POSTBLEND_CURRENT_XY; VIU_OSD_BLEND_RO_CURRENT_XY | 0 twice; 0x0004_0000 twice | **neither moves**: no scan position there |
| **ENCP_INFO_READ** (register 0x271D, 0xFF90_9C74) | 0x807A_02C6, 0xC054_05BE, 0xE1A8_017A on three reads | **a live scan position**: bits 28:16 the line (122, 84, 424: within 0..749), bits 12:0 the pixel (710, 1470, 378: within 0..1649); the three top bits change too. Its neighbours 0x271C, 0x271E, 0x271F read 0 |
| DW-HDMI DESIGN_ID, REVISION, PRODUCT_ID0/1 | 0x20, 0x1A, 0xA0, 0xC1 | |
| FC_INHACTV0/1, FC_INVACTV0/1; TOP STAT0 | 0x00, 0x05; 0xD0, 0x02; 3 | 1280 x 720; hot-plug detect set |

So the hand-over state is the one Part A computes, with three additions: the OSD1 control word has
two more bits set, the OSD colour matrix is missing its last coefficient, and the encoder's
position register gives the line being scanned, which is what a driver needs to check where its
vertical-sync interrupt fires and that its register writes land in blanking (lines 745..749 and
0..24 of 750).

## The display driver on the board (`kernel/src/drivers/meson_vpu.rs`, same day)

- The hand-over snapshot validates and is adopted as computed: 1280x720, stride 5120, canvas
  0x4E at 0x7FC6_C000, encoder 1650x750. The only write at start is the OSD matrix's last
  coefficient, 0 -> **0x1FD8** (what Linux's rounding gives; its other eight values reproduce the
  four words U-Boot wrote). The user saw a correct picture.
- **The vertical-sync interrupt arrives** with VENC_INTCTRL = 2 (the "ENCI line reset" bit Linux
  uses for every output but DSI works for HDMI here), on SPI 3, edge. Reading VENC_INTFLAG first,
  as Linux does, is enough: no storm, no missing interrupt.
- **Where it fires**: over 120 flips the handler was entered on line **0** every time
  (`ENCP_INFO_READ`), and the canvas rewrite (three writes and a read-back: A.8's "six accesses"
  is four) was over on line 0 too. The active picture starts at line 25, so the write has the
  whole leading blanking (0.55 ms at 720p) in hand; none had to be deferred. A canvas entry
  rewritten there shows the new buffer from the first visible line: the flip can be reported
  complete at the writing interrupt, which is the driver's default (60 flips per second;
  `vpu=late` reports at the following one).
- **The frame period** is 16 698..16 700 us (59.880 Hz), not the 16 667 us of exactly 74.25 MHz:
  the pixel clock U-Boot leaves is about 74.10 MHz (computed from the period and the 1650x750
  total, against the kernel's 24 MHz timer).
- An idle desktop takes no display interrupt (the interrupt is enabled only while a flip is in
  flight): 120 flips took an hour of an untouched screen.
- VIU_OSD1_CTRL_STAT2 reads differently from boot to boot in its upper bits (0x00EE_7FC0,
  0x00F9_7FC0): status, not configuration.

## The video plane on the board (`kernel/src/drivers/meson_vpu/video.rs`, `vibe_vpu::video`, same day)

What runs: `DisplayDevice::set_video` takes one NV12 picture in physically contiguous memory
(the topmost of a list), computes its canvas entries and scaler with A.11's formulas (crop added
to the source windows, not swapped) and the next vertical-sync interrupt writes the set in A.11's
order with `VD1_BLEND_SRC_CTRL` last; a new picture with the same layout is two canvas entries
(0x51 chroma, 0x50 luma, 64-bit swap); removing the pictures writes every register back as it
was read before the first one, `VD1_BLEND_SRC_CTRL` first. While video shows, OSD1 uses its
pixels' alpha (CTRL_STAT2 bit 14 clear) with global alpha 0x100, and the OSD blend block is set
for premultiplied pixels as the blend mode says (default `core`: see "Blending premultiplied
OSD1 over the video" below). BT.601 pictures go through VD1's
matrix (vendor register map, 0x3290..0x329D) programmed from BT.601 to BT.709 limited range.
`vpu=video` runs a 21 s self-test before the desktop (three runs, BPI-M2 Pro, HDMI 1280x720;
logs `target/bpi-m5/runs/vplane-*.log`).

Measured:

- **Registers as found** (after U-Boot, before any picture): VD1_IF0_GEN_REG 0x0024_0000, every
  other VD1_IF0 register, AFBC_ENABLE, VD1_AFBCD0_MISC_CTRL and VD1_BLEND_SRC_CTRL 0;
  VPP_SC_MISC 0x8404; VPP_PIC_IN_HEIGHT 0x1FFF; VPP_POSTBLEND_VD1_H/V_START_END 0x77F / 0x437,
  VPP_LINE_IN_LENGTH 0x780, VPP_PREBLEND_H_SIZE 0x0438_0780, HSC_REGION34 0x0780_0780,
  HSC_REGION4 0x77F, VSC_REGION34 0x0438_0438, VSC_REGION4 0x437, both phase steps 0x0100_0000,
  VSC_PHASE_CTRL 0x2424, HSC_PHASE_CTRL 0x0024_0000 (1920x1080 leftovers, the scaler off);
  VPP_SCALE_COEF_IDX 0x144 or 0x142 (differs by boot: an index register); the VD1 matrix
  block 0x3290..0x329D all 0 (enable off).
- **Every register reads back as written** (59 per full set, 49..50 when only the geometry
  changes), read right after the write in the interrupt and again from a thread, except: VD1_IF0_GEN_REG reads bit
  17 set (0x184A_0043 for 0x1848_0043: status), and OSD1's CTRL_STAT bit 21 / CTRL_STAT2 bits 23:16
  (status, A.5). The VD1 interface registers really are at the GXBB numbers + 0x17B0 (A.11): they
  hold what is written there. The VD1 matrix block holds what is written too (its effect on
  the picture is for the supervised run).
- **OSD1's control word**: a read-modify-write in the interrupt switched OSD1 off (bit 21 read
  0), in the first run also at the restore, so the desktop afterwards was most likely black.
  The driver now writes OSD1's words whole, from the values read in thread context, and never
  reads a register in the interrupt except VENC_INTFLAG and ENCP_INFO_READ (A.5, A.15).
- **Timing**: the interrupt is entered on line 0; the whole set (about 60 writes and two canvas
  entries) is over by line 1, the two canvas entries alone on line 0, against an active picture
  starting at line 25: everything lands in the blanking, in every change of every run.
- **A new picture every frame**: 121 pictures queued over 2 s by a thread that waits for each to
  be written, 122 changes, one every 17.39 ms on average (16.70 ms is one frame: about one frame
  in 25 the thread queued after the sync had passed, and the previous picture stayed one more
  frame; none waited more than 100 ms). Each costs six writes and two read-backs.
- **The interrupt**: on only while a change waits; VENC_INTCTRL read 0 after the test.
- **Restore**: all 62 registers read back as found (OSD1's words compared on the bits the plane
  changes and the enable bit).

What a person should see during `vpu=video` (times from the line `vpu: video test: three NV12
pictures`, about 1.1 s after the kernel starts; each stage's own log line gives its start):

| From | Stage | On screen |
|---|---|---|
| +0 s | boot picture | U-Boot's picture, unchanged, 2 s |
| +2.1 s | 1 window (4 s) | the boot picture with the test picture scaled down into its middle quarter (640x360 at 320,180): eight vertical bars white, yellow, cyan, green, magenta, red, blue, black over the top two thirds; below them a grey ramp from black (left) to white (right); black at the bottom; a one-pixel white frame round the picture, a black line inside it; in the black part a band whose right half is opaque mid-grey (0x80) and whose left half is 50 % premultiplied white over black: the same grey if OSD1 is blended as premultiplied, darker (quarter grey) if as straight alpha |
| +6.5 s | 2 window, OSD premultiplied (3 s) | the same rectangle with OSD1_BLEND_SRC_CTRL bit 16 set: **magenta/pink video** (captured), the band's opaque right half grey as in stage 1. Intended: it shows what the bit does |
| +9.6 s | 3 full screen (3 s) | the test picture alone over the whole screen, the white frame on all four screen edges, the band near the bottom (no boot picture) |
| +12.7 s | 4 crop (3 s) | the picture's bottom-right quarter (480x270 from 480,270) scaled 2.67x over the whole screen: four bars magenta, red, blue, black 320 px wide over y 0..240; the right (bright) half of the ramp over y 240..480; black below; white frame on the right and bottom edges only; the band where it is in stage 3 (it belongs to OSD1, not to the picture) |
| +15.8 s | 5 a new picture every frame (2 s) | as stage 3 with the ramp flickering (pictures 0 and 1, ramps black-to-white and white-to-black, alternate each frame); a single captured frame shows either ramp; bars steady |
| +17.9 s | 6 BT.601 (3 s) | a BT.601-encoded picture of the same colours through VD1's matrix: identical to stage 3 if the matrix works; bars of slightly different hue if not |
| +21.0 s | 7 OSD1 off (3 s) | the test picture full screen with OSD1 switched off (no band): the plane alone |
| +24.1 s | end | the boot picture again; the desktop follows about a second later |

**Seen in captured HDMI frames** (four frames of the runs, taken by the user): stage 1 exactly
as described (bars 80 px, ramp black to white, white one-pixel frame, the band's translucent left
half *darker* than its opaque right half: with bit 16 clear OSD1 is blended as **straight
alpha**); stage 2 magenta/pink video with the opaque grey unchanged: bit 16 makes the postblend
*add* OSD1's YUV to the video (a transparent pixel is YUV 16/128/128, so chroma rises by about
128): **bit 16 must stay clear** (the default; `vpu=premult` is for experiments). Stage 4 and a
stage-5 frame geometrically right. So VD1, its canvases, scaler and crop work. Remarks from the
frames: in the full-screen 0.75 scale (stage 5) the picture's right and bottom one-pixel white
lines were not visible (the scaler's last output column/row is not the last source sample, or
the filter dims a one-pixel line); the ramp's quantisation bands looked slightly slanted at both
scales (unexplained); thin colour fringes at bar edges (chroma interpolation, expected).
Consequence for the desktop: fully transparent and opaque pixels are right; translucent
premultiplied pixels over video come out darker (colour multiplied by alpha twice). The vendor's
"alpha divide" (VIU_OSD_BLEND_CTRL1 bit 0, A.6) is the next thing to try for that.

Not seen yet: the BT.601 stage (6) and the OSD1-off stage (7). If nothing shows
in stages 1..6 but stage 7 shows the picture, VD1 works and OSD1's per-pixel alpha does not;
if stage 7 is black too, VD1 does not reach the screen (next suspects: VD2_IF0_GEN_REG, which
Linux writes with VD1's value, and VPP_MISC).

### Blending premultiplied OSD1 over the video, and the scaler's ends (`vpu=blend`, same day)

**The blend modes** (`vibe_vpu::video::Blend`, A.6 "Premultiplied OSD pixels over video" for
the arithmetic). Each writes, while video shows, whole words of OSD1_BLEND_SRC_CTRL,
VIU_OSD1_MALI_UNPACK_CTRL, VIU_OSD_BLEND_DUMMY_DATA0/ALPHA, BLEND0/1_SIZE, VIU_OSD_BLEND_CTRL1
and VIU_OSD_BLEND_CTRL (`video::blend_words`), all saved before the first picture and put back
when it goes:

| Mode (`vpu=` word) | Registers (bench values) | On the board (log) | On screen |
|---|---|---|---|
| `straight` | all as found: BLEND_CTRL 0x8F10_0001 (bypass, bit 26), CTRL1 0, SRC_CTRL 0x0010_0300 | as found | **measured**: translucent too dark |
| `postpremult` (`premult`) | SRC_CTRL bit 16: 0x0011_0300 | reads back | **measured**: magenta video |
| `divide` | CTRL1 = 0x0003_0031 (vendor's value), bypass kept | CTRL1 **reads 0xC031** (bits 17:16 do not hold, 15:14 read set; bit 0 and 5:4 hold); RO_CURRENT_XY still (0x0006_0000) | as `straight`, patch for patch: the divide does nothing on the bypassed input |
| `core` (**default**) | BLEND_CTRL 0x9B10_0001 (bypass off, blend2 inputs premultiplied), MALI_UNPACK 0x1010_1234 (bit 28 on the found 0x0010_1234), sizes 0x02D0_0500, dummy 0/0, CTRL1 as `divide` | all read back but CTRL1 (0xC031); **VIU_OSD_BLEND_RO_CURRENT_XY moves** (e.g. 0x04A2_0267, 0x0136_0003, 0x02E8_0087 a few ms apart): OSD1 now goes through the blend core | **matches the reference**: over the 40 patches the worst difference from stage 1 is 7 levels of 255 (red at 75 % over black), the mean 0.2 |
| `coredin` | as `core` with BLEND_CTRL bit 16 (0x9B11_0001) instead of MALI bit 28 | reads back; core scanning | wrong: every translucent patch magenta (worst difference 172) |
| `coreplain` | as `core` without either mark | reads back; core scanning | as `straight` (worst difference 76): unmarked pixels are taken as straight |

The default is `core` because it is the vendor kernel's own configuration for a premultiplied
layer (OSD through the blend core, MALI_UNPACK bit 28, alpha divide, straight postblend: A.6)
and the board confirms the routing takes effect (the core's position register runs only in the
core modes, every word reads back, every write lands on line 0..1, all 69 registers restored).
And the picture is right: frames of `vpu=blend` captured from the HDMI output (1920x1080 JPEG,
one per stage, the same day) were measured at the centre of every patch. Stage 4 (`core`)
equals stage 1 (the reference) to within 7 levels of 255 at worst and 0.2 on average over the
40 patches; `straight`, `divide` and `coreplain` are equal to each other and up to 76 levels
too dark (white at 25 % over black reads 21 where the reference reads 69; grey over grey dips
from 132 to 101); `coredin` is magenta. So the alpha divide acts only on a layer that goes
through the blend core and is marked premultiplied by MALI_UNPACK bit 28, which is exactly the
vendor's configuration. The same frames show stage 8's white frame on all four sides (the
right and bottom lines that were missing) and stage 7's ramp at 1:1 with upright bands.

Error of the default if it works as the vendor intends: the divide restores C = P / a from an
8-bit P (`P = round(a C / 255)`), so C is off by at most 255 / (2a) before the blend, which
the straight blend multiplies back by a / 255: at most half a level in the result, plus the
matrix's own rounding (the same as for opaque pixels). If the divide were not applied, the
error is that of `straight`: `C a (255 - a) / 255^2`, at most 64 levels (a white pixel at 50 %).

**What a person sees during `vpu=blend`** (times from the kernel's start on the bench run
`target/bpi-m5/runs/blend-122135.log`; 4 s per stage). The video, full screen, is black on the
left half and grey (Y 126 = RGB 128) on the right; OSD1 shows over each half a 5 x 4 grid of
96x96 patches, columns alpha 0, 64, 128, 191, 255 (0..100 %), rows white, black, grey (128),
red; patch centres at x = 80, 200, 320, 440, 560 (left half) and 720, 840, 960, 1080, 1200
(right half), y = 144, 264, 384, 504. Stage N shows N white 32x32 squares in a row from
(16, 16): the marker that identifies a captured frame.

| Kernel time | Stage (markers) | Mode | Expected |
|---|---|---|---|
| 1.4..3.5 s | boot picture | - | U-Boot's picture |
| 3.5 s | 1 reference | straight, patches drawn with **straight** alpha | every patch at its "correct" value |
| 8.1 s | 2 straight | straight, premultiplied patches | the "straight" values (darker) |
| 12.2 s | 3 divide | divide | correct if the divide acts on the bypassed input, else as 2 |
| 16.3 s | 4 core | core (default) | correct if right; desktop gone or shifted if the core's routing were wrong |
| 20.5 s | 5 coredin | coredin | correct if BLEND_CTRL bit 16 marks input 0 |
| 24.7 s | 6 coreplain | coreplain | as 2 if the core takes unmarked pixels as straight |
| 28.8 s | 7 1:1 | core, no patches | the bars picture unscaled at (160, 90): white frame on all four sides, the ramp's steps 4.4 px wide |
| 33.0 s | 8 640x360 | core, no patches | the bars picture in the middle quarter: white frame on all four sides (the right and bottom lines were missing before) |
| 37.4 s | end | - | the boot picture again, then the desktop |

Expected RGB per patch (alpha 0 / 64 / 128 / 191 / 255; the log prints the same table):

| Patch | Over | Correct ("over") | Straight blend of premultiplied pixels (the fault) |
|---|---|---|---|
| white | black | 0, 64, 128, 191, 255 (grey levels) | 0, 16, 64, 143, 255 |
| black | black | 0 everywhere | 0 everywhere |
| grey 128 | black | 0, 32, 64, 96, 128 | 0, 8, 32, 72, 128 |
| red | black | (0,0,0), (64,0,0), (128,0,0), (191,0,0), (255,0,0) | (0,0,0), (16,0,0), (64,0,0), (143,0,0), (255,0,0) |
| white | grey 128 | 128, 160, 192, 223, 255 | 128, 112, 128, 175, 255 |
| black | grey 128 | 128, 96, 64, 32, 0 | 128, 96, 64, 32, 0 (black does not tell) |
| grey 128 | grey 128 | 128 everywhere | 128, 104, 96, 104, 128 |
| red | grey 128 | (128,128,128), (160,96,96), (192,64,64), (223,32,32), (255,0,0) | (128,128,128), (112,96,96), (128,64,64), (175,32,32), (255,0,0) |

The values go through the OSD's RGB to YUV matrix, the postblend in limited-range YUV and the
HDMI output's conversion back (and a JPEG capture): expect a few levels of difference
everywhere, also for the reference; compare the stages with stage 1 and with each other rather
than with the numbers alone. The decisive patches are grey over grey (flat 128 in a correct
blend, a dip to 96 in the fault) and white over black at 50 % (128 against 64).

**The scaler's ends** (the white one-pixel lines missing on the right and bottom): Linux's
setup steps by `n_in / n_out` from phase 0 horizontally and from its vertical phase (0x60 =
0.375 line at 1.5:1). At 960 -> 640 the first output column samples source column 0 (the white
line) but the last samples 958.5, between the black inner line and the white one; vertically
the last line samples 538.875, almost all black inner line. Upscaled (960 -> 1280) the last
sample falls past the picture (959.25). So it was the end handling, not the filter: the left
and top lines sit exactly on a sample, the right and bottom ones never do. The driver now steps
by `(n_in - 1) / (n_out - 1)` (24 fractional bits, rounded down) with initial phase 0 on both
axes (`video::edge_step`): the last output sample is the last source pixel and line to within
2^-24, at a scale error below one pixel over the whole width. Measured written values:
VPP_HSC_START_PHASE_STEP 0x0180_3347 and VPP_VSC_START_PHASE_STEP 0x0180_5B46 at 960x540 ->
640x360 (Linux: 0x0180_0000 both), 0x00BF_F330 / 0x00BF_E936 at 960x540 -> 1280x720,
VPP_VSC_INI_PHASE 0. Stage 8 of `vpu=blend` (and stages 1 and 3 of `vpu=video`) show it.

**The ramp's slanted bands**: the test picture is not the cause (its luma depends on the column
only and its chroma is neutral in the ramp's rows; host test
`the_ramp_does_not_depend_on_the_row`), and the scaler is very unlikely to be: a horizontal
offset that varies by line would shear the colour bars' vertical edges in the same frames, and
they were straight. The likely cause is the output path's quantisation of the scaled ramp: an
upscaled 1-level step becomes intermediate 10-bit values that the 8-bit HDMI output (and the
JPEG capture) rounds or dithers in a pattern that runs diagonally across a band edge. Stage 7
of `vpu=blend` shows the ramp at 1:1 (no scaling at all): if the bands still slant there, it is
the output, not the scaler; if they are straight there and slant only when scaled, it is
the interpolation and rounding of intermediate values (still not a shear of the picture).

`vpu=video` with the new default (run `blend-122305.log`): all seven stages written on lines
0..1, 122 pictures in 2 s at one per vertical sync, all 69 registers restored, the interrupt
off afterwards.

## The decoder on the board (`kernel/src/drivers/meson_vdec/`, `libs/vdec`, same day)

Measured on the BPI-M2 Pro with `vdec=test` (the board check: `kernel/src/drivers/meson_vdec/bench.rs`)
and U-Boot 2024.07's own device tree. Where this disagrees with B.1..B.9, this is right for the board.

**U-Boot's tree** (`fdt print /soc/video-decoder@ff620000`): the node is there and enabled (no
`status`): `compatible = "amlogic,sm1-vdec"`, `reg` 0xFF62_0000/0x1_0000 "dos" and 0xFFD0_E180/0xE4
"esparser", interrupts SPI 44 "vdec" and SPI 32 "esparser", both flags 1 (edge rising: GIC INTIDs 76
and 64), `amlogic,ao-sysctrl` and `amlogic,canvas` phandles, five clocks ("dos_parser", "dos",
"vdec_1", "vdec_hevc", "vdec_hevcf"), `resets` = reset id 40 "esparser". No `power-domains`. So
nothing had to be assumed: the driver takes every address from the node.

**Hand-over** (at the U-Boot prompt): AO_RTI_GEN_PWR_SLEEP0 / ISO0 = 0xFFFF_FEFF (VDEC_1 and HEVC
asleep and isolated); HHI_GCLK_MPEG0..2 = 0xFFFF_FFFF (the parser and DOS gates already on);
HHI_VDEC_CLK_CNTL = HHI_VDEC2_CLK_CNTL = 0; the reset level registers 0xFFFF_FFFF (all released);
PARSER_CONTROL = PARSER_INT_STATUS = 0 (the parser registers read fine with VDEC_1 off).

**What works** (every picture compared, luma and chroma, with what it must be):

| Stream | Pictures | Result | Time per picture |
|---|---|---|---|
| x264 Constrained Baseline, 320x180 (cropped from 192 lines), 30 pictures | 30 x 2 sessions | bit-exact against ffmpeg | 1.65 ms |
| x264 High (CABAC, 3 B pictures), 320x180, 30 pictures | 30 x 2 | bit-exact, timestamps of every packet back once (out of order) | 1.57 ms |
| generated, 328x184 (cropped by 8 right and bottom), 30 pictures, IDR every 10 | 30 x 3 | bit-exact | 1.56 ms |
| generated, 640x480, 24 pictures | 24 x 2 | bit-exact | 1.50 ms |
| generated, 1280x720, 16 pictures | 16 x 2 | bit-exact | 1.49 ms |
| generated 328x184 cut in the middle of the second IDR picture | 10 right, then the cut picture (firmware error count 1, not flagged) | clean end, no hang; the next session decodes normally | |

Time per picture: from the first packet to the last picture, less the CPU's comparison (debug
kernel). It is bounded by the one-packet-at-a-time protocol (a parser interrupt per packet, a
mailbox round trip per picture), not by decoding: 720p of raw samples (1.4 MB per IDR picture)
goes at the same pace as 320x180. Twelve sessions, opened and closed one after the other in one
boot, took 4.8 s with the comparisons; each session powers the decoder up and down.

**Corrections and additions to Part B**:

1. **A second DOS reset is needed** (B.3 steps 5..8). With Linux's order (reset, then memories
   on, then isolation off), every picture that uses the decoder's inverse transform, prediction or
   filter comes out wrong: an x264 stream decodes to plausible but wrong pictures, different on every
   run (as if the decoder's on-chip tables held their power-on contents), while I_PCM and skipped
   macroblocks decode right. Writing DOS_SW_RESET0 = 0xFFFF_FFFC, then 0, once more after
   isolation is off makes every stream bit-exact (30 of 30 pictures, against 0 of 30 without, in the
   same boot). `vibe_vdec::session::Config::reset_after_power`, on by default.
2. **`disable_deblocking_filter_idc` = 1 is not decoded right**: with the deblocking filter off in a
   slice, the bottom four lines of every macroblock row but the last come out undefined (values
   that differ from run to run, the rest of the picture right). With the filter on, even where it
   filters nothing, the same pictures are exact. Not solved (whether firmware or a setting Linux
   does not make either is unknown); the generator writes the filter on by default
   (`synth::Spec::without_deblocking` keeps the failing form). Real streams that switch the filter
   off would show it.
3. **Pictures 256 pixels wide or less do not decode** (176x144, 192x144, 256x144, 100x72, 64x64;
   x264 and generated alike), whatever the height; 320 and wider do (320x176, 320x180, 328x184,
   640x144, 640x480, 1280x720). SRC_CHANGE comes with the right size, is answered, command 9
   comes, then nothing: the VLD stops after 2..7 KiB (VIFIFO_CURR_PTR), MPSR 0x5, CPSR 0x20005,
   no FRAMES_READY, sometimes FATAL_ERROR after about ten packets. Tried without effect: the
   motion-vector buffer at 1 MiB, a 512-byte line pitch, the deblocking filter on, lower levels,
   the second reset. Open. The board check runs one such stream after its verdict, uncounted
   (`limit-qcif`), so a fix shows.
4. **SRC_CHANGE's AV_SCRATCH_1**: bit 31 is set every time (0x81.., 0x83..: meaning unknown); bits
   30:24 are the stream's `max_num_ref_frames` itself (1 for one reference, 3 for x264's three),
   not that minus one. The driver adds one as Linux does, so it gives one reference's worth of
   motion vectors and one picture more than needed. AV_SCRATCH_6: crop bottom in pixels (12 for 180
   lines of 192), as stated.
5. **Command 9** comes once, right after SRC_CHANGE is answered, with AV_SCRATCH_1 = the stream
   offset of the first slice; answered with AV_SCRATCH_0 = 0 as Linux does.
6. **FRAMES_READY** reports one or two pictures at a time; status bits 15:8 read 0x71 or 0x75 (bit
   9, the error flag, clear on good pictures; the other bits undocumented). With B pictures the
   reported offsets come out of order: the offset-to-timestamp match must not forget earlier
   packets once a later one matched (Linux keeps 32; the driver keeps the last 64).
7. **The firmware holds pictures back** (a decoded picture buffer of several pictures, even with
   the VUI's `max_dec_frame_buffering` = 1): the last ones come out only at the end of the stream.
   The end-of-stream sequence (B.3, "Drain": a 16x16 sequence made by `vibe_vdec::synth`, after
   end-of-sequence and end-of-stream NAL units) must have its own SRC_CHANGE **answered**: the driver
   answers it with the buffers already there, the held pictures come out, and the 16x16 picture,
   recognised by the drain packet's timestamp, ends the drain. A slow client must not be judged
   quiet before the events that came meanwhile are handled.
8. **The parser**: its interrupt comes when the 00 00 01 FF tail is found (the packet's own start
   codes do not raise it); it writes the payload and its zero padding into the ring, not the tail.
   An interrupt event left from a previous session must be dropped when a session starts: taken
   for the first packet's, it let the next fetch start while the parser was still busy, and the
   stream broke (stalls, FATAL_ERROR) in the next session.
9. **Recycling**: AV_SCRATCH_7 is sometimes still non-zero when the next picture is returned (1..5
   times per 30-picture run); returned at the next interrupt or release instead, it works (no
   polling).
10. **The workspace offset** (B.9) is right: the firmware writes into the workspace given as
    AV_SCRATCH_1 + 16 MiB (6..133 KB of it non-zero after a session), not 16 MiB below it.
11. **Clock** 0x300 (FCLK_DIV3 undivided) as computed; halving it changed nothing in item 2.
12. A line on the 115 200 baud console takes about 11 ms: logging per protocol event changes the
    decoder's timing completely (`vdec=trace` records events in memory and prints them only for a
    failed run).

**Memory**: the media pool is 64 MiB taken at boot from the buddy allocator in one block (on the
2 GB board at 0x7800_0000); `vdec=off` takes nothing, `vdec=mem:N` sets it. A session takes the
16 MiB ring, the 1.93 MiB workspace, 8 KiB SEI and 20 KiB of extended firmware, a packet buffer
(the largest packet, in 64 KiB steps), the motion vectors and the stream's reference count + 6 pictures (each luma +
chroma in one block); 720p with one reference: about 30 MiB in all.

## Films on the board (`kernel/src/object/vdec.rs`, `user/video`, same day)

The decoder reaches userspace as a session handle (`VDEC_OPEN`..`VDEC_CONTROL`, `vibe_abi::vdec`):
a kernel thread per session drives `meson_vdec` and turns it into two queues (access units in,
events out: a buffer set, pictures with a ticket, the end, an error with a reason); the buffers
are read-only contiguous VMOs over reference-counted media-pool blocks, so a buffer still mapped
or on the video plane never goes back to the pool. The Video app feeds MP4 samples as Annex B
access units with their presentation times, registers the set with the compositor once and shows
pictures on VD1 zero-copy. Measured with `perfapp=video:/lib/video-test/film720.mp4
videomeasure=/lib/video-test/film1080.mp4` (films made by `cargo xtask bpi-m5-sd --test-films`:
`testsrc2`, libx264 High, 3 B pictures, a key frame every 2 s, 8 s at 30 pictures a second,
2.5 / 5 Mbit/s; runs `target/bpi-m5/runs/vplay-124122.log`):

| | 720p30 | 1080p30 |
|---|---|---|
| Decode pass (nothing waits for the pictures) | 3.3 ms per picture (303/s), first after 23 ms | 7.1 ms per picture (141/s), first after 51 ms |
| Packet to picture (decode and reordering) | 71 ms average, 97 ms at most | 158 ms average, 211 ms at most |
| Played (pause at 3 s for 1 s, seek from 5 s to 1 s, to the end) | 360 shown, 0 dropped, 0 late | 361 shown, 0 dropped, 0 late |
| Rate held after the seek | 29.998/s | 29.998/s |
| Seek to the first picture on screen | 119 ms | 249 ms |
| CPU while playing (4 cores) | machine 1 %, app 0.4 %, compositor 0.3 % of a core | machine 1 %, app 0.5 %, compositor 0.3 % |
| Flush (stop, power down and up, firmware, the set kept) | 5.1..5.7 ms | 5.2..5.6 ms |

Without a video plane (`vpu=off`, simplefb) the app converts NV12 to I420 and draws: 720p held
29.998/s with nothing dropped, 14 ms of drawing per picture, the app at 56 % of a core and the
compositor at 19 % (run `vplay-124226.log`). `vdec=mem:24` (too small for 720p's pictures): the
session reports `REASON_MEMORY`, the app says so, the decoder powers down (`vplay-124344.log`).

What the board taught on the way:

1. **The drain's configuration frees every picture** (as `vibe_vdec::sim` models it: after a second
   configuration every picture is the firmware's). A client that holds pictures at the end of a
   film (the one on screen, the queue) would get its buffer overwritten by the end-of-stream
   sequence's 16x16 picture and the bookkeeping fails on the report. The drain's answer now points
   the canvases of the pictures the firmware may use at a scratch block, and the end-of-stream
   picture is recognised by its timestamp before the bookkeeping. Clean ends with pictures held, on
   the board and in the simulator (`flush_after_the_end`).
2. **A flush keeps the buffer set**: stop the firmware, power down and up, start again offering the
   picture and motion-vector buffers (`Session::stop_keeping` / `start_with`); the next SRC_CHANGE
   of the same size takes them, another size frees them (a new set). Two 1080p sets do not fit the
   64 MiB pool, so a reopen with fresh buffers while the old ones are still registered with the
   compositor would fail. After a flush the decoder may write any buffer of the set, the one on
   screen included: the app hides the picture until the first one at the new place.
3. **Timestamps**: the session keeps the last 64 packets' timestamps; the app feeds at most 24
   packets ahead of the pictures out (the 16 MiB stream ring would take a whole film).
4. **Buffers held**: the set is the stream's reference count + 6; the app holds at most four (two
   queued, on screen, the one before), so the decoder always has its references and one to decode
   into.
5. **The clock** (no sound on this board) starts at the first picture after a start or a seek: from
   the press of play the first pictures (decoder start-up, 20..50 ms) would be late, and from a
   seek the first one was dropped as overtaken in the first runs.

Not seen: the translucent desktop pixels over video (another change), fullscreen and the open
dialog on the board (the code is the Pi's), streams with interlaced pictures, films longer than
8 s.

### The freeze: the stop isolated the decoder with memory transactions in flight

**What was seen.** Once, a film restarted by a click froze the whole board about a second later:
no serial output, no network, no panic, the picture still. Rare: the stress below (`videostress=`,
random pauses, seeks to random places, past the end and to the start every 30..730 ms) ran 30
minutes (2 218 seeks, one run with a UDP flood from the PC) without it. It came with the app as it
was at the freeze (a seek past the last picture decoded the rest of the film and threw every
picture away), a UDP flood (2000 packets/s), the compositor's debug server answering mouse moves and
a ping: 2 freezes in 2 runs, after 293 seeks (4 min) and 524 seeks (7 min).

**How it was caught.** With `wdt=` (`docs/bpi-m5-port.md`, "Watchdog and stall reports") the
watchdog reset the board 10 s after the freeze, with no stall report: no CPU was left to write
one. The black box, dumped by U-Boot after the reset, had all four CPUs stop within the same
microseconds; CPU 0 had masked interrupts in `meson_vdec`'s AO power read-modify-write and its
MMIO ring ended (oldest to newest) with the stop sequence: `PARSER_INT_ENABLE` = 0,
`PARSER_INT_STATUS`, `MPSR` = 0, `CPSR` = 0, `ASSIST_MBOX1_MASK` = 0, `DOS_SW_RESET0` twice and
its read-back, a read of `AO_RTI_GEN_PWR_ISO0`, and the write of `AO_RTI_GEN_PWR_ISO0` that sets
VDEC_1's isolation bit: nothing after it on any CPU. Just before, the decoder thread had returned
pictures (`AV_SCRATCH_7`/`8`: the firmware was decoding) and, on another CPU 3 ms earlier,
started a parser fetch.

**Cause.** Isolating VDEC_1 cuts its interface to the memory controller. The B.3 stop (Linux's
`vdec_1_stop`) stops the processors and resets two cores, then isolates at once: when a memory
transaction of the decoder is still in flight (a picture being written, references read), the
DDR controller waits forever for its other half, and every CPU's next DRAM access waits with it:
the whole SoC stops. Fuchsia's `amlogic_decoder` (`Vdec1::PowerOff`) and the vendor driver
(`dec_dmc_port_ctrl`) close the decoder's request port at the memory controller first:
DMC_REQ_CTRL (DMC block + 0, the `vpu` node's "dmc" `reg`) bit 21 on G12A and later (13 before),
cleared, then 10 us, then the isolation; set again after the isolation is lifted at power-up.
The vendor driver also waits for a channel status bit there (not done here: its offset is not in
any open source found).

**Fix** (`vibe_vdec::session::Session::stop`, `power_up`; kernel `drivers/meson_dmc.rs`): after
`MPSR`/`CPSR` = 0 the stop waits (sleeping, bounded) for the firmware's IMEM and LMEM DMA
(`IMEM_DMA_CTRL`, `LMEM_DMA_CTRL` bit 15) as Fuchsia's `StopDecoding` does, and for the local
memory's outstanding write responses (`WRRSP_LMEM` bits 11:0) as Amlogic's V4L2 driver does; after the core
resets it closes the port, waits 70 us, then isolates; the power-up opens it right after the
isolation is lifted. The simulator refuses an isolation with the port open and a firmware start
with it closed (`memory_port_closed_around_isolation`). The boot line now reports DMC_REQ_CTRL as
found. Under the stress that froze the board twice in 817 seeks: with the first form of the fix (port closed, 10 us, the IMEM/LMEM waits) one more freeze after 906 seeks (12
min; its black box was lost to U-Boot's countdown, so where it stopped is unknown) and a clean 20
min (1 530 seeks); then the waits of Amlogic's own V4L2 driver were added (`WRRSP_LMEM`, the local
memory's outstanding write responses, bits 11:0, polled to zero) and the drain made 70 us (that
driver's 60..70 us): two runs of 25 min, 1 926 and 1 824 seeks, no freeze, no late picture.

**Also fixed in passing** (the same class, not the cause): the decoder's interrupt handlers run on
CPU 0 while the session thread runs anywhere; a handler that had read `live` (the decoder
powered) could still be writing `ASSIST_MBOX1_CLR_REG` when the thread powered the block down.
`IrqState::gate` (a spinlock) now covers each handler's look at `live` and its register
accesses, and the thread takes it once after clearing `live`, before isolating or powering down.

# Scope summary

| Goal | Known precisely | Guesswork | Main risk without an emulator |
|---|---|---|---|
| Tear-free flips on U-Boot's mode | canvas format, OSD1 registers, vsync enable/ack as Linux does it, what U-Boot left (A.3) | where in the frame the interrupt fires; which registers are latched | a late write tears; a wrong canvas word blanks the screen (recoverable by rewriting it) |
| Hardware cursor (OSD2) | OSD2 register layout, formats | the whole OSD-blend routing on SM1 (vendor-only) | nothing shows, or OSD1 disappears while experimenting with VIU_OSD_BLEND_CTRL |
| Scaled NV12 video plane | full register set and scaler formulas from Linux, G12A offset | premultiplied-alpha behaviour; colorimetry for non-709 sources | wrong offset/endianness gives nothing or garbage; harmless to the desktop if VD1_BLEND_SRC_CTRL is the last write |
| Mode setting | U-Boot's DMT path, PLL/PHY values for 74.25/148.5 MHz | the bench monitor's EDID; PLL lock behaviour | a dead screen with no error signal; recovery by reboot |
| H.264 decoding | complete host-side protocol from Linux, firmware layout and licence | firmware internals; limits; VIFIFO minimum; EOS stream of our own | the firmware stays silent and there is nothing to inspect but AV_SCRATCH registers; big contiguous allocations |
| Mali 3D | node, clocks, quirk; Panfrost/Mesa sizes | everything in the shader ISA | not worth attempting |

# Sources

Linux (raw.githubusercontent.com/torvalds/linux/master/...):
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_drv.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_drv.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_viu.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_viu.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_vpp.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_vpp.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_venc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_venc.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_vclk.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_vclk.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_plane.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_overlay.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_crtc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_osd_afbcd.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_osd_afbcd.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_rdma.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_registers.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_dw_hdmi.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_dw_hdmi.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_encoder_hdmi.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/meson/meson_encoder_cvbs.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/bridge/synopsys/dw-hdmi.c (line count)
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/bridge/synopsys/dw-hdmi.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/soc/amlogic/meson-canvas.c
- https://raw.githubusercontent.com/torvalds/linux/master/include/linux/soc/amlogic/meson-canvas.h
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/pmdomain/amlogic/meson-ee-pwrc.c
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/clk/meson/g12a.c
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/clock/g12a-clkc.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/power/meson-sm1-power.h
- https://raw.githubusercontent.com/torvalds/linux/master/include/dt-bindings/reset/amlogic,meson-g12a-reset.h
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12-common.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-g12.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi.dtsi
- https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/amlogic/meson-sm1-bananapi-m5.dts
- https://raw.githubusercontent.com/torvalds/linux/master/Documentation/devicetree/bindings/display/amlogic,meson-vpu.yaml
- https://raw.githubusercontent.com/torvalds/linux/master/Documentation/devicetree/bindings/media/amlogic,gx-vdec.yaml
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/staging/media/meson/vdec/ (`vdec.c`, `vdec.h`, `vdec_platform.c`, `vdec_platform.h`, `vdec_1.c`, `vdec_1.h`, `vdec_hevc.c`, `vdec_hevc.h`, `esparser.c`, `esparser.h`, `codec_h264.c`, `codec_h264.h`, `codec_mpeg12.c`, `codec_vp9.c`, `codec_hevc_common.c`, `vdec_helpers.c`, `vdec_helpers.h`, `dos_regs.h`, `hevc_regs.h`, `TODO`, `Makefile`)
- https://raw.githubusercontent.com/torvalds/linux/master/drivers/gpu/drm/panfrost/ (all 24 files, listed through https://api.github.com/repos/torvalds/linux/contents/drivers/gpu/drm/panfrost)

U-Boot (raw.githubusercontent.com/u-boot/u-boot/master/...):
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vpu.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vpu.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vpu_init.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_plane.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_canvas.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_venc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_vclk.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_dw_hdmi.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/meson_registers.h
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/simplefb_common.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/meson/Makefile
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/dw_hdmi.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/video/video-uclass.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/power/domain/meson-ee-pwrc.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-g12-common-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/dts/meson-sm1-u-boot.dtsi
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/mach-meson/board-common.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/boot/bootm.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/arch/arm/lib/bootm.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/drivers/core/root.c
- https://raw.githubusercontent.com/u-boot/u-boot/master/include/dm/device-internal.h

linux-firmware:
- https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/WHENCE
- https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/LICENSES/LICENSE.amlogic_vdec
- https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/tree/meson/vdec (file sizes)
- https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/tree/LICENSES
- https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/log/meson/vdec

Vendor kernel (Amlogic 4.9 as shipped by Hardkernel for the ODROID-C4, S905X3):
- https://raw.githubusercontent.com/hardkernel/linux/odroidc4-4.9.y/drivers/amlogic/media/osd/osd_hw.c

Mesa:
- https://gitlab.freedesktop.org/mesa/mesa/-/archive/main/mesa-main.tar.gz?path=src/panfrost (line counts)

# Not verified

- Every value marked (computed) in A.3, A.11 and A.13: assembled from field definitions, not read
  on the board. The ENCP timing values assume the bench monitor's EDID gives CEA 720p60 with
  positive syncs.
- Whether U-Boot's clock driver applies the DT's assigned VPU (666 MHz) and VAPB (250 MHz) rates.
- Which OSD/VD1/blend registers are double-buffered by the hardware and which take effect at once;
  whether a W0 canvas-index switch or a canvas rewrite is the safer flip.
- Where in the frame the vsync interrupt fires; that `VENC_INTCTRL` bit 1 (ENCI line reset) also
  fires for the ENCP/HDMI output on this board (Linux relies on it); whether reading
  VENC_INTFLAG is the acknowledge; meaning of the CURRENT_XY registers.
- Canvas LUT read-back (DMC_CAV_LUT_ADDR bit 8) semantics.
- Premultiplied-alpha behaviour of OSD over VD1 on SM1 as seen on screen: the straight result and
  the magenta of OSD1_BLEND_SRC_CTRL bit 16 are measured; which of the other modes
  (`vibe_vpu::video::Blend`: alpha divide alone, the blend core with MALI_UNPACK_CTRL bit 28 or
  VIU_OSD_BLEND_CTRL bit 16, the core unmarked) gives the reference picture of `vpu=blend` is for
  captured frames to decide. The default (`core`) is the vendor kernel's production path, chosen
  from its source, not from a picture.
- Whether the alpha divide acts on an input that bypasses the blend core; the meaning of
  VIU_OSD_BLEND_CTRL1 bits 5:4 and 17:16 (the vendor always writes 3); whether
  VIU_OSD_BLEND_CTRL bits 19:16 are per-input premultiplied flags.
- The ramp's slanted bands (see "The video plane on the board"): attributed to the output
  path's quantisation, not to the scaler, from the bars' straight edges; the `vpu=blend` 1:1
  stage is the check.
- U-Boot vs Linux disagreements: VIU_OSD_BLEND_BLEND0/1_SIZE field order; VPP_WRAP_OSD1_MATRIX_
  COEF22 bit position; OSD FIFO burst/hold settings; global alpha 0xFF vs 0x100.
- OSD2 routing through the OSD blender on SM1 (vendor-only knowledge, not reproduced in mainline);
  bottom-to-top order of the VPP postblend slots; the vendor's workaround that keeps the blend-input enable field at 5.
- The OSD's linear-address mode (CTRL_STAT bit 2, BLK1/BLK2_CFG_W4) as a canvas-free alternative
  outside AFBC.
- DMC protection ranges that might block VPU or decoder DMA to some addresses.
- The meaning of VPP_SCALE_COEF_IDX = 0x42 and of IMEM_DMA_CTRL bits 18:16 = 7.
- Colorimetry of VD1 for BT.601 or full-range content; use of VPP_MATRIX_* on SM1. The VD1 matrix
  block at 0x3290..0x329D (vendor map) exists and holds its writes; what it does to the picture is
  not yet seen.
- Everything visible about VD1 on the board beyond the captured frames (see "The video plane on
  the board"): the BT.601 and OSD1-off stages of `vpu=video`.
- VIU_OSD_BLEND_CTRL1 written 0x0003_0031 (the vendor's value) reads 0x0000_C031 on SM1: bits
  17:16 are not held and bits 15:14 read set; their meaning is unknown.
- The minimum workable VIFIFO size (Linux uses 16 MiB); whether the workspace must sit above
  16 MiB; whether the firmware needs zeroed workspace.
- H.264 profile/level limits of `g12a_h264.bin`; 10-bit; interlaced handling; that pictures are
  reported in display order.
- Whether reading DOS or Mali registers with their power or clock off hangs the bus (assumed: do
  not); whether PARSER registers are readable with VDEC_1 powered off.
- Whether a hand-written I_PCM stream works as the end-of-stream packet (it does: see "The decoder
  on the board", item 7).
- SHA-256 of the firmware files (not downloaded); behaviour differences of the board's U-Boot
  2024.07 against master.
- Mali: GPU_ID on this board, Panfrost's "0x7003" product mapping, power behaviour without a DT
  power domain.
