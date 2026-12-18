//! The connection sequence up to capability exchange (MS-RDPBCGR 1.3.1.1): X.224 negotiation,
//! MCS Connect Initial/Response with their GCC conference data, the MCS domain PDUs (Erect
//! Domain, Attach User, Channel Join, Send Data), the Client Info PDU and the licensing PDU a
//! server without licensing sends.
//!
//! Security: standard RDP security (RC4) is never offered. The server selects TLS
//! (`PROTOCOL_SSL`) and nothing else; a client that cannot do TLS is refused with an RDP
//! Negotiation Failure. With TLS, the encryption level is "none": only the Client Info and
//! licensing PDUs carry a (basic) security header.

use alloc::string::String;
use alloc::vec::Vec;

use crate::wire::{Bad, Put, Reader, Res, TPKT_VERSION, X224_CONNECTION_CONFIRM, X224_CONNECTION_REQUEST, utf16le};

/// `requestedProtocols` / `selectedProtocol` bits.
pub const PROTOCOL_RDP: u32 = 0;
pub const PROTOCOL_SSL: u32 = 1;
pub const PROTOCOL_HYBRID: u32 = 2;
pub const PROTOCOL_HYBRID_EX: u32 = 8;

/// Negotiation failure codes.
pub const SSL_REQUIRED_BY_SERVER: u32 = 1;
pub const HYBRID_REQUIRED_BY_SERVER: u32 = 5;
pub const SSL_NOT_ALLOWED_BY_SERVER: u32 = 2;

/// MCS channel ids: the server's user and the I/O channel; static channels follow.
pub const MCS_BASE: u16 = 1001;
pub const SERVER_USER: u16 = 1002;
pub const IO_CHANNEL: u16 = 1003;
pub const FIRST_STATIC: u16 = 1004;
/// The user id given to the client.
pub const CLIENT_USER: u16 = 1007;

/// The X.224 Connection Request: what the client asks for.
#[derive(Debug, PartialEq, Eq)]
pub struct ConnectionRequest {
    pub cookie: Option<String>,
    /// `None` when the request has no RDP Negotiation Request (a pre-5.2 client: standard
    /// security only, which we refuse).
    pub requested: Option<u32>,
}

/// Parses an X.224 Connection Request PDU (TPKT included).
pub fn connection_request(pdu: &[u8]) -> Res<ConnectionRequest> {
    let mut r = Reader::new(pdu);
    if r.u8()? != TPKT_VERSION {
        return Err(Bad("not a TPKT"));
    }
    r.skip(1)?;
    if r.u16_be()? as usize != pdu.len() {
        return Err(Bad("TPKT length"));
    }
    let li = r.u8()? as usize;
    if li + 5 != pdu.len() || li < 6 {
        return Err(Bad("X.224 length indicator"));
    }
    if r.u8()? != X224_CONNECTION_REQUEST {
        return Err(Bad("not an X.224 Connection Request"));
    }
    r.skip(5)?; // DST-REF, SRC-REF, class
    let mut rest = r.rest();
    let mut cookie = None;
    // A routing token or cookie: one CR LF-terminated line.
    if rest.starts_with(b"Cookie: ") {
        let end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or(Bad("cookie without CR LF"))?;
        cookie = Some(String::from_utf8_lossy(&rest[8..end]).into_owned());
        rest = &rest[end + 2..];
    }
    let requested = if rest.len() >= 8 && rest[0] == 0x01 {
        let mut n = Reader::new(rest);
        n.skip(2)?;
        if n.u16()? != 8 {
            return Err(Bad("RDP_NEG_REQ length"));
        }
        Some(n.u32()?)
    } else {
        None
    };
    Ok(ConnectionRequest { cookie, requested })
}

/// The X.224 Connection Confirm: TLS selected (`Ok`), or the failure code to send.
pub fn connection_confirm(req: &ConnectionRequest) -> (Vec<u8>, Result<(), u32>) {
    let (body, result) = match req.requested {
        Some(p) if p & PROTOCOL_SSL != 0 => {
            // RDP_NEG_RSP: extended client data supported (flags 0x01), TLS selected.
            let mut v = alloc::vec![0x02, 0x01, 8, 0];
            v.u32(PROTOCOL_SSL);
            (v, Ok(()))
        }
        // The client insists on NLA (CredSSP) or offers only standard RDP security.
        Some(p) if p & (PROTOCOL_HYBRID | PROTOCOL_HYBRID_EX) != 0 => {
            (failure(SSL_REQUIRED_BY_SERVER), Err(SSL_REQUIRED_BY_SERVER))
        }
        _ => (failure(SSL_REQUIRED_BY_SERVER), Err(SSL_REQUIRED_BY_SERVER)),
    };
    let n = 4 + 7 + body.len();
    let mut v = Vec::with_capacity(n);
    v.extend_from_slice(&[TPKT_VERSION, 0]);
    v.u16_be(n as u16);
    v.push((6 + body.len()) as u8);
    v.push(X224_CONNECTION_CONFIRM);
    v.extend_from_slice(&[0, 0, 0x12, 0x34, 0]);
    v.extend_from_slice(&body);
    (v, result)
}

fn failure(code: u32) -> Vec<u8> {
    let mut v = alloc::vec![0x03, 0, 8, 0];
    v.u32(code);
    v
}

// ---- BER (MCS Connect Initial / Response) ------------------------------------------------------

fn ber_len(r: &mut Reader<'_>) -> Res<usize> {
    let b = r.u8()?;
    match b {
        0..=0x7f => Ok(b as usize),
        0x81 => Ok(r.u8()? as usize),
        0x82 => Ok(r.u16_be()? as usize),
        _ => Err(Bad("BER length")),
    }
}

/// A BER element with tag `tag` (one or two tag bytes): its contents.
fn ber<'a>(r: &mut Reader<'a>, tag: &[u8]) -> Res<&'a [u8]> {
    if r.take(tag.len())? != tag {
        return Err(Bad("unexpected BER tag"));
    }
    let n = ber_len(r)?;
    r.take(n)
}

fn put_ber(out: &mut Vec<u8>, tag: &[u8], body: &[u8]) {
    out.extend_from_slice(tag);
    let n = body.len();
    if n < 0x80 {
        out.push(n as u8);
    } else if n < 0x100 {
        out.extend_from_slice(&[0x81, n as u8]);
    } else {
        out.push(0x82);
        out.u16_be(n as u16);
    }
    out.extend_from_slice(body);
}

/// The GCC user data of an MCS Connect Initial (its BER structure checked on the way).
pub fn connect_initial_user_data(mcs: &[u8]) -> Res<&[u8]> {
    let mut r = Reader::new(mcs);
    let body = ber(&mut r, &[0x7f, 0x65])?;
    let mut b = Reader::new(body);
    ber(&mut b, &[0x04])?; // callingDomainSelector
    ber(&mut b, &[0x04])?; // calledDomainSelector
    ber(&mut b, &[0x01])?; // upwardFlag
    for _ in 0..3 {
        ber(&mut b, &[0x30])?; // target, minimum, maximum domain parameters
    }
    ber(&mut b, &[0x04])
}

// ---- GCC (PER) ---------------------------------------------------------------------------------

fn per_len(r: &mut Reader<'_>) -> Res<usize> {
    let b = r.u8()?;
    if b & 0x80 == 0 {
        Ok(b as usize)
    } else {
        Ok(((b & 0x7f) as usize) << 8 | r.u8()? as usize)
    }
}

fn put_per_len(out: &mut Vec<u8>, n: usize) {
    if n < 0x80 {
        out.push(n as u8);
    } else {
        out.push(0x80 | (n >> 8) as u8);
        out.push(n as u8);
    }
}

/// The client data blocks of a GCC Conference Create Request: the bytes after the
/// "Duca" H.221 key and its length.
pub fn conference_create_request(user_data: &[u8]) -> Res<&[u8]> {
    let at = user_data
        .windows(4)
        .position(|w| w == b"Duca")
        .ok_or(Bad("no GCC client key"))?;
    let mut r = Reader::new(&user_data[at + 4..]);
    let n = per_len(&mut r)?;
    let blocks = r.take(n.min(r.left()))?;
    Ok(blocks)
}

/// What the client says about itself in its data blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientData {
    pub version: u32,
    pub width: u16,
    pub height: u16,
    pub keyboard_layout: u32,
    pub client_name: String,
    /// `highColorDepth` and `supportedColorDepths` (bit 0x0008: 32 bits per pixel).
    pub high_color_depth: u16,
    pub supported_depths: u16,
    pub early_flags: u16,
    /// The protocol the client was told was selected (must equal ours).
    pub selected_protocol: Option<u32>,
    /// Static virtual channels asked for: name and options, in order.
    pub channels: Vec<(String, u32)>,
    /// The client asked for a message channel / monitors (noted, not served).
    pub monitors: u32,
}

/// Parses the client data blocks (CS_CORE, CS_SECURITY, CS_NET, ...); unknown blocks are
/// skipped.
pub fn client_data(mut b: &[u8]) -> Res<ClientData> {
    let mut cd = ClientData::default();
    let mut core = false;
    while b.len() >= 4 {
        let typ = u16::from_le_bytes([b[0], b[1]]);
        let len = u16::from_le_bytes([b[2], b[3]]) as usize;
        if len < 4 || len > b.len() {
            return Err(Bad("client data block length"));
        }
        let body = &b[4..len];
        let mut r = Reader::new(body);
        match typ {
            0xc001 => {
                core = true;
                cd.version = r.u32()?;
                cd.width = r.u16()?;
                cd.height = r.u16()?;
                r.skip(4)?; // colorDepth, SASSequence
                cd.keyboard_layout = r.u32()?;
                r.skip(4)?; // clientBuild
                cd.client_name = utf16le(r.take(32)?);
                // Optional from here on: whatever the client sent.
                let rest = r.rest();
                let at = |o: usize| rest.get(o..o + 2).map(|v| u16::from_le_bytes([v[0], v[1]]));
                // Offsets after clientName: kbType 0, kbSubType 4, kbFn 8, ime 12..76,
                // postBeta2 76, productId 78, serial 80, highColorDepth 84, supported 86,
                // earlyCapabilityFlags 88, digProductId 90..154, connectionType 154, pad 155,
                // serverSelectedProtocol 156.
                cd.high_color_depth = at(84).unwrap_or(0);
                cd.supported_depths = at(86).unwrap_or(0);
                cd.early_flags = at(88).unwrap_or(0);
                cd.selected_protocol = rest
                    .get(156..160)
                    .map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
            }
            0xc003 => {
                let n = r.u32()? as usize;
                if n > 31 {
                    return Err(Bad("too many channels"));
                }
                for _ in 0..n {
                    let name = r.take(8)?;
                    let end = name.iter().position(|&c| c == 0).unwrap_or(8);
                    let opts = r.u32()?;
                    cd.channels
                        .push((String::from_utf8_lossy(&name[..end]).into_owned(), opts));
                }
            }
            0xc005 => {
                r.skip(4)?;
                cd.monitors = r.u32()?;
            }
            _ => {}
        }
        b = &b[len..];
    }
    if !core {
        return Err(Bad("no client core data"));
    }
    Ok(cd)
}

/// The MCS Connect Response carrying the server data blocks (SC_CORE, SC_SECURITY, SC_NET)
/// for a client that asked for `channels` static channels.
pub fn connect_response(client: &ClientData, requested: u32) -> Vec<u8> {
    let mut sd = Vec::new();
    // SC_CORE: RDP 10.x, what the client requested, no early capabilities.
    sd.u16(0x0c01);
    sd.u16(16);
    sd.u32(0x0008_0004);
    sd.u32(requested);
    sd.u32(0);
    // SC_SECURITY: no encryption method or level (TLS carries it).
    sd.u16(0x0c02);
    sd.u16(12);
    sd.u32(0);
    sd.u32(0);
    // SC_NET: the I/O channel and one id per static channel.
    let n = client.channels.len();
    let pad = n % 2 == 1;
    sd.u16(0x0c03);
    sd.u16((8 + 2 * n + if pad { 2 } else { 0 }) as u16);
    sd.u16(IO_CHANNEL);
    sd.u16(n as u16);
    for i in 0..n {
        sd.u16(FIRST_STATIC + i as u16);
    }
    if pad {
        sd.u16(0);
    }
    // GCC Conference Create Response (PER), as Windows servers send it.
    let mut ccr = alloc::vec![0x14, 0x76, 0x0a, 0x01, 0x01, 0x00, 0x01, 0xc0, 0x00];
    ccr.extend_from_slice(b"McDn");
    put_per_len(&mut ccr, sd.len());
    ccr.extend_from_slice(&sd);
    let mut gcc = alloc::vec![0x00, 0x05, 0x00, 0x14, 0x7c, 0x00, 0x01];
    put_per_len(&mut gcc, ccr.len());
    gcc.extend_from_slice(&ccr);
    // MCS Connect-Response (BER): result successful, connect id 0, domain parameters, data.
    let mut params = Vec::new();
    for v in [34u8, 3, 0, 1, 0, 1] {
        put_ber(&mut params, &[0x02], &[v]);
    }
    put_ber(&mut params, &[0x02], &[0x00, 0xff, 0xf8]); // maxMCSPDUsize 65528
    put_ber(&mut params, &[0x02], &[2]);
    let mut body = Vec::new();
    put_ber(&mut body, &[0x0a], &[0]);
    put_ber(&mut body, &[0x02], &[0]);
    put_ber(&mut body, &[0x30], &params);
    put_ber(&mut body, &[0x04], &gcc);
    let mut out = Vec::new();
    put_ber(&mut out, &[0x7f, 0x66], &body);
    out
}

// ---- MCS domain PDUs (PER) -----------------------------------------------------------------------

/// A domain PDU from the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Domain<'a> {
    ErectDomain,
    AttachUser,
    ChannelJoin { channel: u16 },
    SendData { channel: u16, data: &'a [u8] },
    Disconnect,
}

pub fn domain_pdu(b: &[u8]) -> Res<Domain<'_>> {
    let mut r = Reader::new(b);
    let choice = r.u8()? >> 2;
    Ok(match choice {
        1 => Domain::ErectDomain,
        8 => Domain::Disconnect,
        10 => Domain::AttachUser,
        14 => {
            r.u16_be()?; // initiator
            Domain::ChannelJoin {
                channel: r.u16_be()?,
            }
        }
        25 => {
            r.u16_be()?; // initiator
            let channel = r.u16_be()?;
            r.u8()?; // priority and segmentation
            let n = per_len(&mut r)?;
            Domain::SendData {
                channel,
                data: r.take(n)?,
            }
        }
        _ => return Err(Bad("unexpected MCS domain PDU")),
    })
}

/// Attach User Confirm: success, the client's user id.
pub fn attach_user_confirm() -> Vec<u8> {
    let mut v = alloc::vec![0x2e, 0x00];
    v.u16_be(CLIENT_USER - MCS_BASE);
    v
}

/// Channel Join Confirm for `channel`: success.
pub fn channel_join_confirm(channel: u16) -> Vec<u8> {
    let mut v = alloc::vec![0x3e, 0x00];
    v.u16_be(CLIENT_USER - MCS_BASE);
    v.u16_be(channel);
    v.u16_be(channel);
    v
}

/// Send Data Indication: `data` to the client on `channel`.
pub fn send_data_indication(channel: u16, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + data.len());
    v.push(0x68);
    v.u16_be(SERVER_USER - MCS_BASE);
    v.u16_be(channel);
    v.push(0x70);
    put_per_len(&mut v, data.len());
    v.extend_from_slice(data);
    v
}

/// Disconnect Provider Ultimatum (reason: user requested).
pub fn disconnect_ultimatum() -> Vec<u8> {
    alloc::vec![0x21, 0x80]
}

// ---- Client Info and licensing -----------------------------------------------------------------

/// Security header flags.
pub const SEC_INFO_PKT: u16 = 0x0040;
pub const SEC_LICENSE_PKT: u16 = 0x0080;

/// What the Client Info PDU carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientInfo {
    pub domain: String,
    pub user: String,
    /// The password typed in the client (empty: none given). Inside TLS.
    pub password: String,
    /// The client asked to log on with it at once (`INFO_AUTOLOGON`).
    pub autologon: bool,
}

/// Parses a Client Info PDU (security header included).
pub fn client_info(b: &[u8]) -> Res<ClientInfo> {
    let mut r = Reader::new(b);
    let flags = r.u16()?;
    r.skip(2)?;
    if flags & SEC_INFO_PKT == 0 {
        return Err(Bad("not a Client Info PDU"));
    }
    r.skip(4)?; // codePage
    let info_flags = r.u32()?;
    if info_flags & 0x10 == 0 {
        return Err(Bad("Client Info not in Unicode"));
    }
    let lens = [r.u16()?, r.u16()?, r.u16()?, r.u16()?, r.u16()?];
    let mut field = |n: u16| -> Res<String> { Ok(utf16le(r.take(n as usize + 2)?)) };
    let domain = field(lens[0])?;
    let user = field(lens[1])?;
    let password = field(lens[2])?;
    Ok(ClientInfo {
        domain,
        user,
        password,
        autologon: info_flags & 0x8 != 0,
    })
}

/// The licensing PDU a server without a licence server sends: "valid client" (no
/// transition), with its basic security header.
pub fn license_valid_client() -> Vec<u8> {
    let mut v = Vec::with_capacity(20);
    v.u16(SEC_LICENSE_PKT);
    v.u16(0);
    // Preamble: ERROR_ALERT, version 3, 16 bytes.
    v.extend_from_slice(&[0xff, 0x03]);
    v.u16(16);
    v.u32(0x0000_0007); // STATUS_VALID_CLIENT
    v.u32(0x0000_0002); // ST_NO_TRANSITION
    v.u16(0x0004); // BB_ERROR_BLOB
    v.u16(0);
    v
}
