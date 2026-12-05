//! HCI commands: opcodes and the H4 bytes of a command packet.

/// Opcode from its group (OGF) and command (OCF).
pub const fn opcode(ogf: u16, ocf: u16) -> u16 {
    ogf << 10 | ocf
}

// Link control (OGF 0x01).
pub const INQUIRY: u16 = opcode(0x01, 0x0001);
pub const INQUIRY_CANCEL: u16 = opcode(0x01, 0x0002);
pub const REMOTE_NAME_REQUEST: u16 = opcode(0x01, 0x0019);
// Controller and baseband (OGF 0x03).
pub const SET_EVENT_MASK: u16 = opcode(0x03, 0x0001);
pub const RESET: u16 = opcode(0x03, 0x0003);
pub const WRITE_LOCAL_NAME: u16 = opcode(0x03, 0x0013);
pub const READ_LOCAL_NAME: u16 = opcode(0x03, 0x0014);
pub const WRITE_SCAN_ENABLE: u16 = opcode(0x03, 0x001a);
pub const WRITE_CLASS_OF_DEVICE: u16 = opcode(0x03, 0x0024);
pub const WRITE_INQUIRY_MODE: u16 = opcode(0x03, 0x0045);
pub const WRITE_LE_HOST_SUPPORTED: u16 = opcode(0x03, 0x006d);
// Informational (OGF 0x04).
pub const READ_LOCAL_VERSION: u16 = opcode(0x04, 0x0001);
pub const READ_LOCAL_FEATURES: u16 = opcode(0x04, 0x0003);
pub const READ_BUFFER_SIZE: u16 = opcode(0x04, 0x0005);
pub const READ_BD_ADDR: u16 = opcode(0x04, 0x0009);
// LE (OGF 0x08).
pub const LE_SET_EVENT_MASK: u16 = opcode(0x08, 0x0001);
pub const LE_READ_BUFFER_SIZE: u16 = opcode(0x08, 0x0002);
pub const LE_SET_SCAN_PARAMETERS: u16 = opcode(0x08, 0x000b);
pub const LE_SET_SCAN_ENABLE: u16 = opcode(0x08, 0x000c);
// Broadcom vendor commands (OGF 0x3f).
pub const BCM_UPDATE_BAUD_RATE: u16 = opcode(0x3f, 0x0018);
pub const BCM_WRITE_RAM: u16 = opcode(0x3f, 0x004c);
pub const BCM_LAUNCH_RAM: u16 = opcode(0x3f, 0x004e);
pub const BCM_DOWNLOAD_MINIDRIVER: u16 = opcode(0x3f, 0x002e);

/// Most parameter bytes a command carries.
pub const MAX_PARAMS: usize = 255;
/// H4 bytes of the largest command: type, opcode, length, parameters.
pub const MAX_H4: usize = 4 + MAX_PARAMS;

/// Writes the H4 bytes of command `op` with `params` into `out`; returns their length, or
/// `None` if `params` is too long or `out` too small.
pub fn h4(op: u16, params: &[u8], out: &mut [u8]) -> Option<usize> {
    let n = 4 + params.len();
    if params.len() > MAX_PARAMS || out.len() < n {
        return None;
    }
    out[0] = crate::h4::COMMAND;
    out[1..3].copy_from_slice(&op.to_le_bytes());
    out[3] = params.len() as u8;
    out[4..n].copy_from_slice(params);
    Some(n)
}

/// Parameters of LE Set Scan Parameters: `active` scanning (scan requests: names come in the
/// scan responses), interval and window in 0.625 ms units, public own address, accept all.
pub fn le_scan_parameters(active: bool, interval: u16, window: u16) -> [u8; 7] {
    let i = interval.to_le_bytes();
    let w = window.to_le_bytes();
    [active as u8, i[0], i[1], w[0], w[1], 0, 0]
}

/// Parameters of Inquiry: the general inquiry access code, `length` x 1.28 s, unlimited
/// responses.
pub fn inquiry(length: u8) -> [u8; 5] {
    [0x33, 0x8b, 0x9e, length.clamp(1, 0x30), 0]
}

/// Parameters of Broadcom's Update UART Baud Rate (the chip switches once it has answered).
pub fn bcm_baud_rate(baud: u32) -> [u8; 6] {
    let b = baud.to_le_bytes();
    [0, 0, b[0], b[1], b[2], b[3]]
}
