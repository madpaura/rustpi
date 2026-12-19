//! The registers the driver touches, by block and byte offset (`docs/bpi-m5-display-video.md`
//! section 0 and Part B; Linux `dos_regs.h`, `esparser.c`, `vdec_1.c`). The blocks' addresses
//! come from the device tree: the `vdec` node's "dos" and "esparser" `reg`, its
//! `amlogic,ao-sysctrl` block, and the HHI system controller.

/// A register block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Block {
    /// The decoder cores (0xFF62_0000 on the board, 64 KiB).
    Dos,
    /// The elementary-stream parser (0xFFD0_E180, 0xE4 bytes).
    Parser,
    /// The always-on RTI block (0xFF80_0000): power sleep and isolation bits.
    Ao,
    /// The HHI system controller (0xFF63_C000): the decoder's clock.
    Hhi,
    /// The DDR memory controller (0xFF63_8000, the `vpu` node's "dmc" block): the decoder's
    /// request port.
    Dmc,
}

/// One register: its block and byte offset, and its name for logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reg {
    pub block: Block,
    pub off: u32,
    pub name: &'static str,
}

const fn dos(off: u32, name: &'static str) -> Reg {
    Reg {
        block: Block::Dos,
        off,
        name,
    }
}

const fn parser(off: u32, name: &'static str) -> Reg {
    Reg {
        block: Block::Parser,
        off,
        name,
    }
}

impl Reg {
    /// The register `n` words after this one (the AV_SCRATCH and ANC arrays).
    pub const fn plus(self, words: u32) -> Reg {
        Reg {
            block: self.block,
            off: self.off + 4 * words,
            name: self.name,
        }
    }
}

/// Bytes of each block the driver needs mapped.
pub const DOS_SPAN: u32 = 0x1_0000;
pub const PARSER_SPAN: u32 = 0xE4;
pub const AO_SPAN: u32 = 0xF0;
pub const HHI_SPAN: u32 = 0x1E8;

// The AMRISC processor and its instruction memory DMA.
pub const MPSR: Reg = dos(0x0C04, "MPSR");
pub const CPSR: Reg = dos(0x0C84, "CPSR");
pub const IMEM_DMA_CTRL: Reg = dos(0x0D00, "IMEM_DMA_CTRL");
/// The firmware's local-memory DMA (Fuchsia `LmemDmaCtrl`, word 0x350): bit 15 busy.
pub const LMEM_DMA_CTRL: Reg = dos(0x0D40, "LMEM_DMA_CTRL");
/// Write responses the local memory still waits for, bits 11:0 (Amlogic's V4L2 H.264 driver,
/// `reg_defines.h` word 0x353, polled to zero in `aml_stop_vdec_hw`).
pub const WRRSP_LMEM: Reg = dos(0x0D4C, "WRRSP_LMEM");
pub const WRRSP_PENDING: u32 = 0xFFF;
pub const IMEM_DMA_ADR: Reg = dos(0x0D04, "IMEM_DMA_ADR");
pub const IMEM_DMA_COUNT: Reg = dos(0x0D08, "IMEM_DMA_COUNT");
/// IMEM_DMA_CTRL: start, and busy while it reads 1.
pub const IMEM_DMA_BUSY: u32 = 1 << 15;
/// IMEM_DMA_CTRL as Linux writes it (bits 18:16 = 7, meaning undocumented).
pub const IMEM_DMA_START: u32 = 0x0007_8000;

// The mailbox the firmware interrupts the host with.
pub const ASSIST_MBOX1_CLR_REG: Reg = dos(0x01D4, "ASSIST_MBOX1_CLR_REG");
pub const ASSIST_MBOX1_MASK: Reg = dos(0x01D8, "ASSIST_MBOX1_MASK");

pub const GCLK_EN: Reg = dos(0x260C, "GCLK_EN");
pub const MDEC_PIC_DC_CTRL: Reg = dos(0x2638, "MDEC_PIC_DC_CTRL");
/// MDEC_PIC_DC_CTRL: NV12 (two-plane) output.
pub const DC_CTRL_NV12: u32 = 1 << 17;
pub const DC_CTRL_BIT31: u32 = 1 << 31;
/// 24 words: the canvases of output picture k (`uv << 16 | uv << 8 | y`).
pub const ANC0_CANVAS_ADDR: Reg = dos(0x2640, "ANC_CANVAS_ADDR");
pub const MDEC_PIC_DC_THRESH: Reg = dos(0x26E0, "MDEC_PIC_DC_THRESH");

// The firmware's scratch registers (the command/status protocol).
pub const AV_SCRATCH_0: Reg = dos(0x2700, "AV_SCRATCH_0");
pub const AV_SCRATCH_1: Reg = dos(0x2704, "AV_SCRATCH_1");
pub const AV_SCRATCH_2: Reg = dos(0x2708, "AV_SCRATCH_2");
pub const AV_SCRATCH_3: Reg = dos(0x270C, "AV_SCRATCH_3");
pub const AV_SCRATCH_4: Reg = dos(0x2710, "AV_SCRATCH_4");
pub const AV_SCRATCH_5: Reg = dos(0x2714, "AV_SCRATCH_5");
pub const AV_SCRATCH_6: Reg = dos(0x2718, "AV_SCRATCH_6");
pub const AV_SCRATCH_7: Reg = dos(0x271C, "AV_SCRATCH_7");
pub const AV_SCRATCH_8: Reg = dos(0x2720, "AV_SCRATCH_8");
pub const AV_SCRATCH_9: Reg = dos(0x2724, "AV_SCRATCH_9");
pub const AV_SCRATCH_A: Reg = dos(0x2728, "AV_SCRATCH_A");
pub const AV_SCRATCH_B: Reg = dos(0x272C, "AV_SCRATCH_B");
pub const AV_SCRATCH_C: Reg = dos(0x2730, "AV_SCRATCH_C");
pub const AV_SCRATCH_D: Reg = dos(0x2734, "AV_SCRATCH_D");
pub const AV_SCRATCH_E: Reg = dos(0x2738, "AV_SCRATCH_E");
pub const AV_SCRATCH_F: Reg = dos(0x273C, "AV_SCRATCH_F");
pub const AV_SCRATCH_G: Reg = dos(0x2740, "AV_SCRATCH_G");
pub const AV_SCRATCH_H: Reg = dos(0x2744, "AV_SCRATCH_H");
pub const AV_SCRATCH_I: Reg = dos(0x2748, "AV_SCRATCH_I");
pub const AV_SCRATCH_J: Reg = dos(0x274C, "AV_SCRATCH_J");
/// AV_SCRATCH_J: SEI data ready (acknowledged by writing 0).
pub const SEI_READY: u32 = 1 << 15;

// The VLD's view of the stream ring (VIFIFO).
pub const POWER_CTL_VLD: Reg = dos(0x3020, "POWER_CTL_VLD");
pub const VLD_MEM_VIFIFO_START_PTR: Reg = dos(0x3100, "VIFIFO_START_PTR");
pub const VLD_MEM_VIFIFO_CURR_PTR: Reg = dos(0x3104, "VIFIFO_CURR_PTR");
pub const VLD_MEM_VIFIFO_END_PTR: Reg = dos(0x3108, "VIFIFO_END_PTR");
pub const VLD_MEM_VIFIFO_CONTROL: Reg = dos(0x3110, "VIFIFO_CONTROL");
pub const VLD_MEM_VIFIFO_WP: Reg = dos(0x3114, "VIFIFO_WP");
pub const VLD_MEM_VIFIFO_LEVEL: Reg = dos(0x311C, "VIFIFO_LEVEL");
pub const VLD_MEM_VIFIFO_BUF_CNTL: Reg = dos(0x3120, "VIFIFO_BUF_CNTL");
pub const VLD_MEM_VIFIFO_WRAP_COUNT: Reg = dos(0x3144, "VIFIFO_WRAP_COUNT");
/// VIFIFO_CONTROL: level count 0x11, fill on level, empty and fill enable.
pub const VIFIFO_CONTROL_RUN: u32 = 0x0011_0406;

// DOS top.
pub const DOS_SW_RESET0: Reg = dos(0xFC00, "DOS_SW_RESET0");
pub const DOS_GCLK_EN0: Reg = dos(0xFC04, "DOS_GCLK_EN0");
pub const DOS_GEN_CTRL0: Reg = dos(0xFC08, "DOS_GEN_CTRL0");
pub const DOS_MEM_PD_VDEC: Reg = dos(0xFCC0, "DOS_MEM_PD_VDEC");
pub const DOS_VDEC_MCRCC_STALL_CTRL: Reg = dos(0xFD00, "DOS_VDEC_MCRCC_STALL_CTRL");

// The elementary-stream parser.
pub const PARSER_CONTROL: Reg = parser(0x00, "PARSER_CONTROL");
pub const PARSER_FETCH_ADDR: Reg = parser(0x04, "PARSER_FETCH_ADDR");
pub const PARSER_FETCH_CMD: Reg = parser(0x08, "PARSER_FETCH_CMD");
pub const PARSER_CONFIG: Reg = parser(0x14, "PARSER_CONFIG");
pub const PFIFO_WR_PTR: Reg = parser(0x18, "PFIFO_WR_PTR");
pub const PFIFO_RD_PTR: Reg = parser(0x1C, "PFIFO_RD_PTR");
pub const PARSER_SEARCH_PATTERN: Reg = parser(0x24, "PARSER_SEARCH_PATTERN");
pub const PARSER_SEARCH_MASK: Reg = parser(0x28, "PARSER_SEARCH_MASK");
pub const PARSER_INT_ENABLE: Reg = parser(0x2C, "PARSER_INT_ENABLE");
pub const PARSER_INT_STATUS: Reg = parser(0x30, "PARSER_INT_STATUS");
pub const PARSER_ES_CONTROL: Reg = parser(0x5C, "PARSER_ES_CONTROL");
pub const PARSER_VIDEO_START_PTR: Reg = parser(0x80, "PARSER_VIDEO_START_PTR");
pub const PARSER_VIDEO_END_PTR: Reg = parser(0x84, "PARSER_VIDEO_END_PTR");
pub const PARSER_VIDEO_WP: Reg = parser(0x88, "PARSER_VIDEO_WP");
pub const PARSER_VIDEO_RP: Reg = parser(0x8C, "PARSER_VIDEO_RP");
pub const PARSER_VIDEO_HOLE: Reg = parser(0x90, "PARSER_VIDEO_HOLE");
/// PARSER_INT_STATUS: start code found (the packet's 00 00 01 FF tail: packet consumed).
pub const PARSER_INT_SC_FOUND: u32 = 1 << 0;
/// PARSER_INT_ENABLE: the host interrupt.
pub const PARSER_INT_HOST_EN: u32 = 1 << 8;
/// PARSER_CONTROL: search, start (the idle state), and with write and the packet length.
pub const PARSER_SEARCH_START: u32 = 0x3;
pub const PARSER_WRITE: u32 = 0x20;
/// PARSER_CONFIG: empty count 10, ES write cycle 1, fetch cycle 16; then with 24-bit start codes.
pub const PARSER_CONFIG_INIT: u32 = 0x000A_1010;
pub const PARSER_CONFIG_RUN: u32 = 0x000A_1810;
pub const PARSER_PATTERN: u32 = 0x0000_0100;
pub const PARSER_MASK: u32 = 0xFFFF_FF00;

// Power (shared with every other domain: read-modify-write under the kernel's lock).
pub const AO_RTI_GEN_PWR_SLEEP0: Reg = Reg {
    block: Block::Ao,
    off: 0xE8,
    name: "AO_RTI_GEN_PWR_SLEEP0",
};
pub const AO_RTI_GEN_PWR_ISO0: Reg = Reg {
    block: Block::Ao,
    off: 0xEC,
    name: "AO_RTI_GEN_PWR_ISO0",
};
/// The VDEC_1 bit of SLEEP0 and ISO0 on SM1 (G12A uses other bits: not supported).
pub const PWR_VDEC_1: u32 = 1 << 1;

/// The memory controller's request enables (DMC_REQ_CTRL at the DMC block's start: Fuchsia's
/// `amlogic_decoder` `DmcReqCtrl`, the Amlogic vendor driver's `dec_dmc_port_ctrl`). One bit per
/// client port; the decoder's (the DOS VDEC interface) is bit 21 on G12A and later (bit 13
/// before). Shared with every other client: read-modify-write under the kernel's lock.
pub const DMC_REQ_CTRL: Reg = Reg {
    block: Block::Dmc,
    off: 0x0,
    name: "DMC_REQ_CTRL",
};
pub const DMC_REQ_VDEC: u32 = 1 << 21;

/// The decoder's clock: VDEC_1 in bits 11:0 (mux 11:9, gate 8, divider 6:0).
pub const HHI_VDEC_CLK_CNTL: Reg = Reg {
    block: Block::Hhi,
    off: 0x1E0,
    name: "HHI_VDEC_CLK_CNTL",
};
pub const VDEC_CLK_MASK: u32 = 0xFFF;
/// FCLK_DIV3 (666.7 MHz) undivided, gate off; then the gate.
pub const VDEC_CLK_SELECT: u32 = 1 << 9;
pub const VDEC_CLK_GATE: u32 = 1 << 8;

/// The registers worth logging when something goes wrong (read only with the block powered).
pub const DUMP: &[Reg] = &[
    MPSR,
    CPSR,
    IMEM_DMA_CTRL,
    MDEC_PIC_DC_CTRL,
    AV_SCRATCH_0,
    AV_SCRATCH_1,
    AV_SCRATCH_2,
    AV_SCRATCH_3,
    AV_SCRATCH_4,
    AV_SCRATCH_5,
    AV_SCRATCH_6,
    AV_SCRATCH_7,
    AV_SCRATCH_8,
    AV_SCRATCH_9,
    AV_SCRATCH_A,
    AV_SCRATCH_B,
    AV_SCRATCH_C,
    AV_SCRATCH_D,
    AV_SCRATCH_E,
    AV_SCRATCH_F,
    AV_SCRATCH_G,
    AV_SCRATCH_H,
    AV_SCRATCH_I,
    AV_SCRATCH_J,
    POWER_CTL_VLD,
    VLD_MEM_VIFIFO_START_PTR,
    VLD_MEM_VIFIFO_CURR_PTR,
    VLD_MEM_VIFIFO_END_PTR,
    VLD_MEM_VIFIFO_CONTROL,
    VLD_MEM_VIFIFO_WP,
    VLD_MEM_VIFIFO_LEVEL,
    VLD_MEM_VIFIFO_BUF_CNTL,
    PARSER_CONTROL,
    PARSER_CONFIG,
    PARSER_INT_ENABLE,
    PARSER_INT_STATUS,
    PARSER_VIDEO_START_PTR,
    PARSER_VIDEO_END_PTR,
    PARSER_VIDEO_WP,
    PARSER_VIDEO_RP,
    PARSER_VIDEO_HOLE,
];
