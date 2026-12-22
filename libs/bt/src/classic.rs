//! Classic Bluetooth (BR/EDR) over HCI: the link-control commands a host needs to page and
//! accept devices, Secure Simple Pairing, encryption and synchronous (voice) links, and the
//! events that answer them (Bluetooth Core, Vol 4, Part E, 7.1 and 7.7).
//!
//! Commands are built into fixed arrays (no allocation); events are parsed from an
//! [`Event`](crate::event::Event)'s parameters into small typed values, `None` when malformed.

use crate::cmd::opcode;
use crate::{BdAddr, le16};

// ---- commands -------------------------------------------------------------------------------

// Link control (OGF 0x01).
pub const CREATE_CONNECTION: u16 = opcode(0x01, 0x0005);
pub const DISCONNECT: u16 = opcode(0x01, 0x0006);
pub const CREATE_CONNECTION_CANCEL: u16 = opcode(0x01, 0x0008);
pub const ACCEPT_CONNECTION_REQUEST: u16 = opcode(0x01, 0x0009);
pub const REJECT_CONNECTION_REQUEST: u16 = opcode(0x01, 0x000a);
pub const LINK_KEY_REQUEST_REPLY: u16 = opcode(0x01, 0x000b);
pub const LINK_KEY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x000c);
pub const PIN_CODE_REQUEST_REPLY: u16 = opcode(0x01, 0x000d);
pub const PIN_CODE_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x000e);
pub const AUTHENTICATION_REQUESTED: u16 = opcode(0x01, 0x0011);
pub const SET_CONNECTION_ENCRYPTION: u16 = opcode(0x01, 0x0013);
pub const READ_REMOTE_FEATURES: u16 = opcode(0x01, 0x001b);
pub const SETUP_SYNCHRONOUS_CONNECTION: u16 = opcode(0x01, 0x0028);
pub const ACCEPT_SYNCHRONOUS_CONNECTION: u16 = opcode(0x01, 0x0029);
pub const REJECT_SYNCHRONOUS_CONNECTION: u16 = opcode(0x01, 0x002a);
pub const IO_CAPABILITY_REQUEST_REPLY: u16 = opcode(0x01, 0x002b);
pub const USER_CONFIRMATION_REQUEST_REPLY: u16 = opcode(0x01, 0x002c);
pub const USER_CONFIRMATION_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x002d);
pub const USER_PASSKEY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x002f);
pub const IO_CAPABILITY_REQUEST_NEGATIVE_REPLY: u16 = opcode(0x01, 0x0034);
// Link policy (OGF 0x02).
pub const EXIT_SNIFF_MODE: u16 = opcode(0x02, 0x0004);
pub const WRITE_LINK_POLICY: u16 = opcode(0x02, 0x000d);
pub const WRITE_DEFAULT_LINK_POLICY: u16 = opcode(0x02, 0x000f);
// Controller and baseband (OGF 0x03).
pub const WRITE_PAGE_TIMEOUT: u16 = opcode(0x03, 0x0018);
pub const WRITE_VOICE_SETTING: u16 = opcode(0x03, 0x0026);
pub const WRITE_SYNC_FLOW_CONTROL: u16 = opcode(0x03, 0x002f);
pub const WRITE_EXTENDED_INQUIRY_RESPONSE: u16 = opcode(0x03, 0x0052);
pub const WRITE_SIMPLE_PAIRING_MODE: u16 = opcode(0x03, 0x0056);
// Broadcom: where SCO audio goes (the chip's PCM pins by default).
pub const BCM_WRITE_SCO_PCM_INT_PARAM: u16 = opcode(0x3f, 0x001c);

/// `WRITE_SCAN_ENABLE` values.
pub const SCAN_OFF: u8 = 0;
pub const SCAN_INQUIRY: u8 = 1;
pub const SCAN_PAGE: u8 = 2;

/// ACL packet types we accept on a link: DM1, DH1, DM3, DH3, DM5, DH5 (the EDR 2/3 Mbit/s
/// types are allowed by default; their bits mean "do not use").
pub const ACL_PACKET_TYPES: u16 = 0xcc18;

/// IO capabilities (SSP): we have neither a display nor a keyboard on the link's terms, so
/// pairing is Just Works.
pub const IO_NO_INPUT_NO_OUTPUT: u8 = 0x03;
/// Authentication requirements: general bonding, no MITM protection (Just Works).
pub const AUTH_GENERAL_BONDING: u8 = 0x04;

/// Link key types (Link Key Notification).
pub const KEY_COMBINATION: u8 = 0x00;
pub const KEY_UNAUTHENTICATED_P192: u8 = 0x04;
pub const KEY_AUTHENTICATED_P192: u8 = 0x05;
pub const KEY_CHANGED_COMBINATION: u8 = 0x06;
pub const KEY_UNAUTHENTICATED_P256: u8 = 0x07;
pub const KEY_AUTHENTICATED_P256: u8 = 0x08;

/// Link policy: role switch and sniff mode allowed (headsets ask for sniff when idle).
pub const POLICY_ROLE_SWITCH: u16 = 0x0001;
pub const POLICY_SNIFF: u16 = 0x0004;

/// Voice settings (Write Voice Setting, synchronous links): 16-bit signed linear PCM to and
/// from the host, CVSD on the air (narrowband voice, 8 kHz), or transparent data (mSBC
/// wideband speech, 16 kHz, coded by the host).
pub const VOICE_CVSD_16BIT: u16 = 0x0060;
pub const VOICE_TRANSPARENT: u16 = 0x0063;

/// Voice packet types: allowed (HV3, EV3), or for the EDR types "do not use".
pub const SCO_HV3: u16 = 0x0004;
pub const ESCO_EV3: u16 = 0x0008;
pub const ESCO_NO_2EV3: u16 = 0x0040;
pub const ESCO_NO_EDR: u16 = 0x03c0;

/// Create Connection: page `addr` (its page scan repetition mode and clock offset from an
/// inquiry, else R1 and 0), letting the device take the central role if it asks.
pub fn create_connection(addr: BdAddr, psrm: u8, clock_offset: u16) -> [u8; 13] {
    let mut p = [0u8; 13];
    p[..6].copy_from_slice(&addr.0);
    p[6..8].copy_from_slice(&ACL_PACKET_TYPES.to_le_bytes());
    p[8] = psrm.min(2);
    p[10..12].copy_from_slice(&(clock_offset | if clock_offset != 0 { 0x8000 } else { 0 }).to_le_bytes());
    p[12] = 1; // allow role switch
    p
}

/// Accept Connection Request: stay peripheral (`role` 1) or ask to be central (0).
pub fn accept_connection(addr: BdAddr, role: u8) -> [u8; 7] {
    let mut p = [0u8; 7];
    p[..6].copy_from_slice(&addr.0);
    p[6] = role;
    p
}

/// Reject Connection Request with `reason` (0x0f: unacceptable address, 0x0d: no resources).
pub fn reject_connection(addr: BdAddr, reason: u8) -> [u8; 7] {
    let mut p = [0u8; 7];
    p[..6].copy_from_slice(&addr.0);
    p[6] = reason;
    p
}

/// Disconnect with `reason` (0x13: remote user terminated).
pub fn disconnect(handle: u16, reason: u8) -> [u8; 3] {
    let h = handle.to_le_bytes();
    [h[0], h[1], reason]
}

/// Link Key Request Reply: the stored key for `addr`.
pub fn link_key_reply(addr: BdAddr, key: &[u8; 16]) -> [u8; 22] {
    let mut p = [0u8; 22];
    p[..6].copy_from_slice(&addr.0);
    p[6..].copy_from_slice(key);
    p
}

/// IO Capability Request Reply: Just Works, general bonding, no out-of-band data.
pub fn io_capability_reply(addr: BdAddr) -> [u8; 9] {
    let mut p = [0u8; 9];
    p[..6].copy_from_slice(&addr.0);
    p[6] = IO_NO_INPUT_NO_OUTPUT;
    p[7] = 0;
    p[8] = AUTH_GENERAL_BONDING;
    p
}

/// A command whose only parameter is a connection handle (Authentication Requested, Read
/// Remote Supported Features).
pub fn handle(handle: u16) -> [u8; 2] {
    (handle & 0x0fff).to_le_bytes()
}

/// Set Connection Encryption on or off.
pub fn set_encryption(handle: u16, on: bool) -> [u8; 3] {
    let h = (handle & 0x0fff).to_le_bytes();
    [h[0], h[1], on as u8]
}

/// A command whose only parameter is a connection handle (Exit Sniff Mode...).
pub fn handle_param(handle: u16) -> [u8; 2] {
    (handle & 0x0fff).to_le_bytes()
}

/// Write Link Policy Settings for one link.
pub fn link_policy(handle: u16, policy: u16) -> [u8; 4] {
    let h = (handle & 0x0fff).to_le_bytes();
    let p = policy.to_le_bytes();
    [h[0], h[1], p[0], p[1]]
}

/// What a synchronous (voice) link should carry: Setup/Accept Synchronous Connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncParams {
    /// Bytes per second each way (8000: 64 kbit/s, CVSD or mSBC alike).
    pub bandwidth: u32,
    /// Most latency in ms (0xffff: don't care).
    pub max_latency: u16,
    pub voice: u16,
    /// 0 none, 1 power, 2 link quality, 0xff don't care.
    pub retransmission: u8,
    pub packet_types: u16,
}

impl SyncParams {
    /// Narrowband (CVSD on the air, 16-bit PCM over HCI), best first: eSCO S3 (2-EV3), S1
    /// (EV3), then plain SCO (HV3) for old headsets.
    pub const CVSD: [SyncParams; 3] = [
        SyncParams::new(10, VOICE_CVSD_16BIT, 1, ESCO_NO_EDR & !ESCO_NO_2EV3),
        SyncParams::new(7, VOICE_CVSD_16BIT, 1, ESCO_NO_EDR | ESCO_EV3),
        SyncParams::new(0xffff, VOICE_CVSD_16BIT, 1, ESCO_NO_EDR | SCO_HV3),
    ];
    /// Wideband (mSBC frames as transparent data), best first: eSCO T2 (2-EV3), T1 (EV3).
    pub const MSBC: [SyncParams; 2] = [
        SyncParams::new(13, VOICE_TRANSPARENT, 2, ESCO_NO_EDR & !ESCO_NO_2EV3),
        SyncParams::new(8, VOICE_TRANSPARENT, 2, ESCO_NO_EDR | ESCO_EV3),
    ];

    const fn new(max_latency: u16, voice: u16, retransmission: u8, packet_types: u16) -> Self {
        Self {
            bandwidth: 8000,
            max_latency,
            voice,
            retransmission,
            packet_types,
        }
    }

    fn put(&self, p: &mut [u8]) {
        p[0..4].copy_from_slice(&self.bandwidth.to_le_bytes());
        p[4..8].copy_from_slice(&self.bandwidth.to_le_bytes());
        p[8..10].copy_from_slice(&self.max_latency.to_le_bytes());
        p[10..12].copy_from_slice(&self.voice.to_le_bytes());
        p[12] = self.retransmission;
        p[13..15].copy_from_slice(&self.packet_types.to_le_bytes());
    }
}

/// Setup Synchronous Connection on ACL link `handle`.
pub fn setup_sync(handle: u16, s: &SyncParams) -> [u8; 17] {
    let mut p = [0u8; 17];
    p[..2].copy_from_slice(&(handle & 0x0fff).to_le_bytes());
    s.put(&mut p[2..]);
    p
}

/// Accept Synchronous Connection Request from `addr`.
pub fn accept_sync(addr: BdAddr, s: &SyncParams) -> [u8; 21] {
    let mut p = [0u8; 21];
    p[..6].copy_from_slice(&addr.0);
    s.put(&mut p[6..]);
    p
}

/// Broadcom's Write SCO PCM Int Param: synchronous audio over HCI (the host's) instead of the
/// chip's PCM pins, which nothing on a Raspberry Pi listens to.
pub fn bcm_sco_over_hci() -> [u8; 5] {
    // Routing 1 (transport), then rate, frame type, sync and clock mode, as Raspberry Pi
    // users set them (they describe the pins, unused then).
    [1, 2, 0, 1, 1]
}

/// Class of device we announce: computer (major 1), desktop (minor 1); services: audio
/// (bit 21), rendering (bit 18), capturing (bit 19)... only audio and rendering: we are a
/// source of sound.
pub const CLASS_OF_DEVICE: [u8; 3] = [0x04, 0x01, 0x24];

/// An extended inquiry response holding `name` (complete, or shortened to fit) and nothing else:
/// 240 bytes, FEC not required (the first byte of the command).
pub fn eir_name(name: &str) -> [u8; 241] {
    let mut p = [0u8; 241];
    let b = name.as_bytes();
    let mut n = b.len().min(238);
    while !name.is_char_boundary(n) {
        n -= 1;
    }
    p[1] = n as u8 + 1;
    p[2] = if n == b.len() {
        crate::event::AD_NAME_COMPLETE
    } else {
        crate::event::AD_NAME_SHORT
    };
    p[3..3 + n].copy_from_slice(&b[..n]);
    p
}

// ---- events ---------------------------------------------------------------------------------

pub const CONNECTION_COMPLETE: u8 = 0x03;
pub const CONNECTION_REQUEST: u8 = 0x04;
pub const AUTHENTICATION_COMPLETE: u8 = 0x06;
pub const REMOTE_FEATURES_COMPLETE: u8 = 0x0b;
pub const ROLE_CHANGE: u8 = 0x12;
pub const MODE_CHANGE: u8 = 0x14;
pub const PIN_CODE_REQUEST: u8 = 0x16;
pub const LINK_KEY_REQUEST: u8 = 0x17;
pub const LINK_KEY_NOTIFICATION: u8 = 0x18;
pub const SYNC_CONNECTION_COMPLETE: u8 = 0x2c;
pub const IO_CAPABILITY_REQUEST: u8 = 0x31;
pub const IO_CAPABILITY_RESPONSE: u8 = 0x32;
pub const USER_CONFIRMATION_REQUEST: u8 = 0x33;
pub const USER_PASSKEY_REQUEST: u8 = 0x34;
pub const SIMPLE_PAIRING_COMPLETE: u8 = 0x36;

/// Link types in Connection Request / Complete.
pub const LINK_SCO: u8 = 0x00;
pub const LINK_ACL: u8 = 0x01;
pub const LINK_ESCO: u8 = 0x02;

/// The event mask for a classic and LE host: every event of the first page (bits 0..61:
/// classic connections, SSP, synchronous links, encryption key refresh, LE meta).
pub const EVENT_MASK: u64 = 0x3fff_ffff_ffff_ffff;

fn addr(p: &[u8], at: usize) -> Option<BdAddr> {
    BdAddr::from_wire(p.get(at..)?)
}

/// Connection Complete: (status, handle, address, link type, encrypted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionComplete {
    pub status: u8,
    pub handle: u16,
    pub addr: BdAddr,
    pub link: u8,
    pub encrypted: bool,
}

pub fn connection_complete(p: &[u8]) -> Option<ConnectionComplete> {
    (p.len() == 11).then_some(())?;
    Some(ConnectionComplete {
        status: p[0],
        handle: le16(p, 1)? & 0x0fff,
        addr: addr(p, 3)?,
        link: p[9],
        encrypted: p[10] != 0,
    })
}

/// Connection Request: (address, class of device, link type).
pub fn connection_request(p: &[u8]) -> Option<(BdAddr, u32, u8)> {
    (p.len() == 10).then_some(())?;
    let class = p[6] as u32 | (p[7] as u32) << 8 | (p[8] as u32) << 16;
    Some((addr(p, 0)?, class, p[9]))
}

/// An event whose parameters are a status and a connection handle (Authentication Complete),
/// possibly followed by more.
pub fn status_handle(p: &[u8]) -> Option<(u8, u16)> {
    Some((*p.first()?, le16(p, 1)? & 0x0fff))
}

/// An event whose parameters start with an address (Link Key Request, IO Capability Request,
/// User Passkey Request, PIN Code Request).
pub fn address(p: &[u8]) -> Option<BdAddr> {
    (p.len() >= 6).then_some(())?;
    addr(p, 0)
}

/// Link Key Notification: (address, key, key type).
pub fn link_key_notification(p: &[u8]) -> Option<(BdAddr, [u8; 16], u8)> {
    (p.len() == 23).then_some(())?;
    Some((addr(p, 0)?, p[6..22].try_into().ok()?, p[22]))
}

/// User Confirmation Request: (address, the six-digit value both sides show).
pub fn user_confirmation(p: &[u8]) -> Option<(BdAddr, u32)> {
    (p.len() == 10).then_some(())?;
    Some((addr(p, 0)?, u32::from_le_bytes(p[6..10].try_into().ok()?)))
}

/// IO Capability Response: (address, IO capability, OOB present, authentication requirements).
pub fn io_capability_response(p: &[u8]) -> Option<(BdAddr, u8, u8, u8)> {
    (p.len() == 9).then_some(())?;
    Some((addr(p, 0)?, p[6], p[7], p[8]))
}

/// Simple Pairing Complete: (status, address).
pub fn simple_pairing_complete(p: &[u8]) -> Option<(u8, BdAddr)> {
    (p.len() == 7).then_some(())?;
    Some((p[0], addr(p, 1)?))
}

/// Role Change: (status, address, new role: 0 central, 1 peripheral).
pub fn role_change(p: &[u8]) -> Option<(u8, BdAddr, u8)> {
    (p.len() == 8).then_some(())?;
    Some((p[0], addr(p, 1)?, p[7]))
}

/// Mode Change: (status, handle, mode: 0 active, 2 sniff; interval in 0.625 ms slots).
pub fn mode_change(p: &[u8]) -> Option<(u8, u16, u8, u16)> {
    (p.len() == 6).then_some(())?;
    Some((p[0], le16(p, 1)? & 0x0fff, p[3], le16(p, 4)?))
}

/// Synchronous Connection Complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncComplete {
    pub status: u8,
    pub handle: u16,
    pub addr: BdAddr,
    /// [`LINK_SCO`] or [`LINK_ESCO`].
    pub link: u8,
    /// Bytes per packet each way (0 for SCO: the HCI packet size is the host's choice).
    pub rx_len: u16,
    pub tx_len: u16,
    /// 2 CVSD, 3 transparent (mSBC), 0 µ-law, 1 A-law.
    pub air_mode: u8,
}

pub fn sync_complete(p: &[u8]) -> Option<SyncComplete> {
    (p.len() == 17).then_some(())?;
    Some(SyncComplete {
        status: p[0],
        handle: le16(p, 1)? & 0x0fff,
        addr: addr(p, 3)?,
        link: p[9],
        rx_len: le16(p, 12)?,
        tx_len: le16(p, 14)?,
        air_mode: p[16],
    })
}

/// Read Remote Supported Features Complete: (status, handle, the 8 feature bytes).
pub fn remote_features(p: &[u8]) -> Option<(u8, u16, [u8; 8])> {
    (p.len() == 11).then_some(())?;
    Some((p[0], le16(p, 1)? & 0x0fff, p[3..11].try_into().ok()?))
}

/// Page scan repetition mode and clock offset of an inquiry result (`at`: the start of the
/// response), as Create Connection wants them.
pub fn inquiry_paging(p: &[u8], at: usize, rssi_variant: bool) -> Option<(u8, u16)> {
    let psrm = *p.get(at + 6)?;
    let co = if rssi_variant { at + 11 } else { at + 12 };
    Some((psrm, le16(p, co)? & 0x7fff))
}

// ---- synchronous (SCO) data -----------------------------------------------------------------

/// A synchronous data packet's header and samples (H4 type byte removed).
#[derive(Debug, PartialEq, Eq)]
pub struct Sco<'a> {
    pub handle: u16,
    /// Packet status (bits 12..13): 0 correct, 1 possibly invalid, 2 no data, 3 partly lost.
    pub status: u8,
    pub data: &'a [u8],
}

impl<'a> Sco<'a> {
    pub fn parse(p: &'a [u8]) -> Option<Self> {
        let hf = le16(p, 0)?;
        let len = *p.get(2)? as usize;
        let data = p.get(3..)?;
        (data.len() == len).then_some(Sco {
            handle: hf & 0x0fff,
            status: ((hf >> 12) & 3) as u8,
            data,
        })
    }
}

/// The H4 bytes of a synchronous data packet: `data` (at most 255 bytes) on `handle`.
pub fn h4_sco(handle: u16, data: &[u8], out: &mut [u8]) -> Option<usize> {
    let n = 4 + data.len();
    if data.len() > 255 || out.len() < n {
        return None;
    }
    out[0] = crate::h4::SCO;
    out[1..3].copy_from_slice(&(handle & 0x0fff).to_le_bytes());
    out[3] = data.len() as u8;
    out[4..n].copy_from_slice(data);
    Some(n)
}
