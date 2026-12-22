//! HCI over the UART: commands and their completions, events, ACL and synchronous data queued
//! for the host, ACL flow control (the controller's buffer credits: one pool for LE links and
//! one for classic links, or one shared by both when the controller has no LE buffers of its
//! own), and the controller's bring-up (LE, and classic: Secure Simple Pairing, page scan).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_bt::event::{self, Event as HciEvent};
use vibe_bt::h4::{self, Deframer, Push};
use vibe_bt::{BdAddr, chan, classic, cmd, hcd, l2cap};

use super::uart::Uart;
use crate::drivers::bcm2835_mbox;
use crate::time::Instant;
use crate::{bootargs, info, sched, warn};

/// The chip's patch file, installed by xtask when the build host has it.
/// The patch for the board's chip: the Model B's BCM43430A1, the B+'s and the Pi 4's BCM4345C0
/// (experimental).
fn firmware() -> &'static str {
    if super::is_cyw43455() {
        "/lib/firmware/brcm/BCM4345C0.hcd"
    } else {
        "/lib/firmware/brcm/BCM43430A1.hcd"
    }
}
/// How long a command may take to be answered.
const CMD_TIMEOUT: Duration = Duration::from_millis(1000);
/// Number Of Completed Packets.
const NUM_COMPLETED_PACKETS: u8 = 0x13;
/// Broadcom: Write BD_ADDR.
const BCM_WRITE_BD_ADDR: u16 = cmd::opcode(0x3f, 0x0001);
/// Broadcom: Update UART Baud Rate (2 reserved bytes, then the rate, little-endian).
const BCM_UPDATE_BAUD_RATE: u16 = cmd::opcode(0x3f, 0x0018);
/// The chip's speed after a reset or power-up (and after a patch is launched).
pub const BOOT_BAUD: u32 = 115_200;
/// The working speed: Raspberry Pi OS's on the 3B. No flow control is wired there, so a faster
/// line would lose bytes whenever the receive interrupt is late (32-byte FIFO: 350 us here).
const FAST_BAUD: u32 = 921_600;

/// A packet for the host: H4 type and bytes.
pub struct Packet {
    pub kind: u8,
    pub data: Vec<u8>,
}

pub struct Hci {
    pub u: &'static Uart,
    de: Deframer,
    /// Bytes taken from the UART's ring and not yet deframed.
    rx: [u8; 256],
    rx_at: usize,
    rx_len: usize,
    /// Events and ACL data nobody waited for, in order.
    pub inbox: VecDeque<Packet>,
    /// LE ACL packets the controller can take now, and its packet size.
    credits: u16,
    pub acl_len: usize,
    /// Classic ACL packets it can take now and their size (with `shared`, the LE pool is
    /// the only one: classic links draw from `credits`).
    bredr_credits: u16,
    pub bredr_len: usize,
    shared: bool,
    /// Synchronous (voice) packets: size and how many the controller buffers.
    pub sco_len: usize,
    pub sco_num: u16,
    /// Classic connection handles (their packets use the classic pool).
    classic: Vec<u16>,
    /// Packets sent and not yet completed, per connection handle.
    outstanding: Vec<(u16, u16)>,
    /// ACL packets received and sent since start (diagnostics).
    pub acl_in: u32,
    pub acl_out: u32,
    /// This controller's address.
    pub addr: BdAddr,
    /// The line's speed now.
    baud: u32,
}

impl Hci {
    pub fn new(u: &'static Uart) -> Self {
        Self {
            u,
            de: Deframer::new(),
            rx: [0; 256],
            rx_at: 0,
            rx_len: 0,
            inbox: VecDeque::new(),
            credits: 0,
            acl_len: 27,
            bredr_credits: 0,
            bredr_len: 27,
            shared: true,
            sco_len: 0,
            sco_num: 0,
            classic: Vec::new(),
            outstanding: Vec::new(),
            acl_in: 0,
            acl_out: 0,
            addr: BdAddr::default(),
            baud: BOOT_BAUD,
        }
    }

    /// Reset, address, firmware patch, LE setup.
    pub fn bring_up(&mut self) -> Result<(), String> {
        // A chip left mid-packet by the firmware: one retry after the first reset.
        if self.command(cmd::RESET, &[]).is_err() {
            self.flush_rx();
            self.command(cmd::RESET, &[])
                .map_err(|e| alloc::format!("no answer from the chip to HCI Reset ({e})"))?;
        }
        self.identify("ROM");
        // Fast first: the patch then takes a tenth of the time.
        self.speed_up();
        // The patch comes with the system image, which may not be mounted yet (as WiFi).
        let mut fw = None;
        for _ in 0..100 {
            fw = crate::fs::initrd::system_file(firmware());
            if fw.is_some() || crate::fs::initrd::system_file("/bin/init").is_some() {
                break;
            }
            sched::sleep(Duration::from_millis(50));
        }
        match fw {
            Some(fw) => {
                if let Err(e) = self.patch(fw) {
                    // A bad or foreign file must not cost Bluetooth: back to the ROM.
                    warn!(
                        "bt: firmware patch failed ({}): running the ROM firmware",
                        e
                    );
                    sched::sleep(Duration::from_millis(250));
                    self.recover()
                        .map_err(|e| alloc::format!("HCI Reset after a failed patch: {e}"))?;
                    self.identify("ROM");
                }
            }
            None => info!(
                "bt: no {} in the system image: running the ROM firmware",
                firmware()
            ),
        }
        // Launching a patch restarted the chip at its boot speed.
        self.speed_up();
        self.set_board_address();
        // Every event of the first page: classic connections and Secure Simple Pairing,
        // synchronous links, encryption key refresh (bit 47) and LE meta (bit 61); LE:
        // connection complete, advertising reports, connection update, remote features, LTK
        // request.
        self.command(cmd::SET_EVENT_MASK, &classic::EVENT_MASK.to_le_bytes())
            .map_err(|e| alloc::format!("Set Event Mask: {e}"))?;
        let _ = self.command(cmd::LE_SET_EVENT_MASK, &0x1fu64.to_le_bytes());
        let _ = self.command(cmd::WRITE_LE_HOST_SUPPORTED, &[1, 0]);
        let b = self
            .command(cmd::LE_READ_BUFFER_SIZE, &[])
            .map_err(|e| alloc::format!("LE Read Buffer Size: {e}"))?;
        let (mut len, mut num) = (
            u16::from_le_bytes([b[0], *b.get(1).unwrap_or(&0)]) as usize,
            *b.get(2).unwrap_or(&0) as u16,
        );
        // The classic (BR/EDR) buffers: ACL length (2), SCO length (1), ACL count (2), SCO
        // count (2).
        let b = self
            .command(cmd::READ_BUFFER_SIZE, &[])
            .map_err(|e| alloc::format!("Read Buffer Size: {e}"))?;
        let (bredr_len, bredr_num) = if b.len() >= 7 {
            self.sco_len = b[2] as usize;
            self.sco_num = u16::from_le_bytes([b[5], b[6]]);
            (
                u16::from_le_bytes([b[0], b[1]]) as usize,
                u16::from_le_bytes([b[3], b[4]]),
            )
        } else {
            (27, 1)
        };
        self.shared = num == 0;
        if self.shared {
            // LE shares the classic ACL buffers.
            len = bredr_len;
            num = bredr_num;
        }
        self.acl_len = len.max(27);
        self.credits = num.max(1);
        self.bredr_len = bredr_len.max(27);
        self.bredr_credits = bredr_num.max(1);
        info!(
            "bt: ACL buffers: LE {} of {} bytes, classic {} of {} bytes{}, SCO {} of {} bytes",
            self.credits,
            self.acl_len,
            self.bredr_credits,
            self.bredr_len,
            if self.shared { " (shared)" } else { "" },
            self.sco_num,
            self.sco_len
        );
        self.classic_setup();
        Ok(())
    }

    /// Classic Bluetooth: Secure Simple Pairing, who we are (class, name, extended inquiry
    /// response), inquiry results with names, role switch and sniff, a 5 s page timeout, and
    /// page scan: paired headsets call us back when they are switched on (we are not
    /// discoverable: pairing is started from here). Failures cost only classic links.
    fn classic_setup(&mut self) {
        let name = bootargs::value("btname").unwrap_or("RustPi");
        let mut local = [0u8; 248];
        let n = name.len().min(247);
        local[..n].copy_from_slice(&name.as_bytes()[..n]);
        let steps: [(&str, u16, &[u8]); 9] = [
            ("Simple Pairing Mode", classic::WRITE_SIMPLE_PAIRING_MODE, &[1]),
            ("Class of Device", cmd::WRITE_CLASS_OF_DEVICE, &classic::CLASS_OF_DEVICE),
            ("Local Name", cmd::WRITE_LOCAL_NAME, &local),
            ("Inquiry Mode", cmd::WRITE_INQUIRY_MODE, &[2]),
            (
                "Default Link Policy",
                classic::WRITE_DEFAULT_LINK_POLICY,
                &(classic::POLICY_ROLE_SWITCH | classic::POLICY_SNIFF).to_le_bytes(),
            ),
            ("Page Timeout", classic::WRITE_PAGE_TIMEOUT, &0x2000u16.to_le_bytes()),
            // A headset's voice comes to us, not to the chip's sound pins.
            (
                "Voice over HCI",
                classic::BCM_WRITE_SCO_PCM_INT_PARAM,
                &classic::bcm_sco_over_hci(),
            ),
            (
                "Voice Setting",
                classic::WRITE_VOICE_SETTING,
                &classic::VOICE_CVSD_16BIT.to_le_bytes(),
            ),
            ("Scan Enable", cmd::WRITE_SCAN_ENABLE, &[classic::SCAN_PAGE]),
        ];
        for (what, op, p) in steps {
            if let Err(e) = self.command(op, p) {
                warn!("bt: classic setup: {}: {}", what, e);
            }
        }
        if let Err(e) = self.command(
            classic::WRITE_EXTENDED_INQUIRY_RESPONSE,
            &classic::eir_name(name),
        ) {
            warn!("bt: classic setup: Extended Inquiry Response: {}", e);
        }
    }

    /// Marks `handle` as a classic link (its packets use the classic buffers).
    pub fn set_classic(&mut self, handle: u16) {
        if !self.classic.contains(&handle) {
            self.classic.push(handle);
        }
    }

    fn is_classic(&self, handle: u16) -> bool {
        !self.shared && self.classic.contains(&handle)
    }

    /// The board's own address, as Raspberry Pi OS derives it (b8:27:eb and the low three bytes
    /// of the serial number XOR 0xaa): the ROM's is a placeholder shared by every chip, and
    /// paired devices remember the address.
    /// The Pi 4's firmware writes the board's real address into the tree's Bluetooth node
    /// (`local-bd-address`, least significant byte first): that one wins when it is set.
    fn set_board_address(&mut self) {
        let from_tree = crate::dtb::get()
            .find_compatible("brcm,bcm43438-bt")
            .find_map(|n| n.prop("local-bd-address"))
            .and_then(|p| <[u8; 6]>::try_from(p).ok())
            .filter(|a| *a != [0; 6]);
        let a = match from_tree {
            Some(a) => BdAddr(a),
            None => {
                let Some(serial) = bcm2835_mbox::board_serial() else {
                    return;
                };
                let s = serial.to_le_bytes();
                BdAddr([s[0] ^ 0xaa, s[1] ^ 0xaa, s[2] ^ 0xaa, 0xeb, 0x27, 0xb8])
            }
        };
        match self.command(BCM_WRITE_BD_ADDR, &a.0) {
            Ok(_) => {
                self.addr = a;
                info!("bt: address {}", a);
                crate::hwinfo::set("bluetooth.address", &alloc::format!("{a}"));
            }
            Err(e) => warn!("bt: setting the board's address failed: {}", e),
        }
    }

    /// Reads and logs version, address and name; records them in hwinfo.
    fn identify(&mut self, what: &str) {
        if let Ok(v) = self.command(cmd::READ_LOCAL_VERSION, &[])
            && v.len() >= 8
        {
            let hci = v[0];
            let manufacturer = u16::from_le_bytes([v[4], v[5]]);
            let subver = u16::from_le_bytes([v[6], v[7]]);
            let s = alloc::format!(
                "Bluetooth {} (HCI {}, manufacturer {}{}, LMP subversion {:#06x})",
                vibe_bt::version_name(hci),
                hci,
                manufacturer,
                if manufacturer == 15 { " Broadcom" } else { "" },
                subver
            );
            info!("bt: {} firmware: {}", what, s);
            crate::hwinfo::set("bluetooth.version", &s);
        }
        if let Ok(a) = self.command(cmd::READ_BD_ADDR, &[])
            && let Some(addr) = BdAddr::from_wire(&a)
        {
            self.addr = addr;
            crate::hwinfo::set("bluetooth.address", &alloc::format!("{addr}"));
        }
        let chip = if super::is_cyw43455() {
            "Cypress CYW43455 / BCM4345C0 (UART, H4, experimental)"
        } else {
            "Broadcom BCM43430A1 (UART, H4)"
        };
        crate::hwinfo::set("bluetooth.chip", chip);
        crate::hwinfo::set("bluetooth.firmware", what);
    }

    /// Reprograms our end of the line; drops what was received.
    fn set_line(&mut self, baud: u32) {
        self.u.configure(baud);
        self.flush_rx();
        self.baud = baud;
    }

    /// Moves the line to [`FAST_BAUD`] (no-op if there), checking the chip answers at the new
    /// speed; stays at the boot speed (a warning) when it does not.
    fn speed_up(&mut self) {
        if self.baud == FAST_BAUD {
            return;
        }
        let from = self.baud;
        let mut p = [0u8; 6];
        p[2..].copy_from_slice(&FAST_BAUD.to_le_bytes());
        // Answered at the old speed; the chip switches right after.
        if let Err(e) = self.command(BCM_UPDATE_BAUD_RATE, &p) {
            warn!(
                "bt: the chip refused {} baud ({}): staying at {}",
                FAST_BAUD, e, from
            );
            return;
        }
        self.set_line(FAST_BAUD);
        sched::sleep(Duration::from_millis(10));
        if self.command(cmd::READ_LOCAL_VERSION, &[]).is_ok() {
            info!("bt: UART at {} baud", FAST_BAUD);
            return;
        }
        warn!("bt: no answer at {} baud: back to {}", FAST_BAUD, from);
        self.set_line(from);
        let _ = self.recover();
    }

    /// HCI Reset at the current speed, else at the boot speed (a chip that restarted).
    fn recover(&mut self) -> Result<(), String> {
        self.flush_rx();
        if self.command(cmd::RESET, &[]).is_ok() {
            return Ok(());
        }
        self.set_line(BOOT_BAUD);
        self.command(cmd::RESET, &[]).map(|_| ())
    }

    /// Downloads a `.hcd` patch, then resets into it.
    fn patch(&mut self, fw: &[u8]) -> Result<(), String> {
        let records = hcd::validate(fw)
            .map_err(|at| alloc::format!("{}: truncated record at byte {}", firmware(), at))?;
        let t = Instant::now();
        self.command(cmd::BCM_DOWNLOAD_MINIDRIVER, &[])
            .map_err(|e| alloc::format!("Download Minidriver: {e}"))?;
        // The minidriver needs a moment before the first record (Linux: 50 ms).
        sched::sleep(Duration::from_millis(50));
        for r in hcd::records(fw).flatten() {
            self.command(r.opcode, r.params)
                .map_err(|e| alloc::format!("firmware record {:#06x}: {e}", r.opcode))?;
        }
        // Launch RAM restarts the chip at its boot speed.
        sched::sleep(Duration::from_millis(250));
        self.set_line(BOOT_BAUD);
        self.command(cmd::RESET, &[])
            .map_err(|e| alloc::format!("HCI Reset after the patch: {e}"))?;
        info!(
            "bt: firmware patch: {} records, {} bytes in {} ms",
            records,
            fw.len(),
            (Instant::now() - t).as_millis()
        );
        self.identify("patched");
        Ok(())
    }

    /// Sends a command and waits for its completion (or its status, for commands that only
    /// report one): the return parameters after the status byte.
    pub fn command(&mut self, op: u16, params: &[u8]) -> Result<Vec<u8>, String> {
        let mut out = [0u8; cmd::MAX_H4];
        let n = cmd::h4(op, params, &mut out).ok_or("command too long")?;
        let deadline = Instant::now() + CMD_TIMEOUT;
        if !self.u.write(&out[..n], deadline) {
            return Err(String::from("the chip did not accept the command (CTS)"));
        }
        let r = self.pump(deadline, |e| {
            if let Some((o, st, ret)) = e.command_complete()
                && o == op
            {
                return Some(if st == 0 { Ok(ret.to_vec()) } else { Err(st) });
            }
            if let Some((o, st)) = e.command_status()
                && o == op
            {
                return Some(if st == 0 { Ok(Vec::new()) } else { Err(st) });
            }
            None
        });
        match r {
            Some(Ok(v)) => Ok(v),
            Some(Err(st)) => Err(alloc::format!(
                "status {:#04x} ({})",
                st,
                event::status_name(st)
            )),
            None => Err(String::from("timed out")),
        }
    }

    /// Sends an L2CAP frame on `cid` of classic link `handle`, cut to the controller's buffer
    /// size, waiting (bounded) for a credit before each piece. False if it could not be sent
    /// (then a piece may be missing: the peer drops the frame).
    pub fn send_l2cap_classic(&mut self, handle: u16, cid: u16, payload: &[u8]) -> bool {
        let len = if self.shared { self.acl_len } else { self.bredr_len };
        let mut pieces: Vec<Vec<u8>> = Vec::new();
        if !chan::h4_fragments(handle, cid, payload, len, |p| {
            pieces.push(p.to_vec());
            true
        }) {
            return false;
        }
        pieces.iter().all(|p| self.send_acl_packet(handle, p))
    }

    /// One H4 ACL packet on `handle`, after a credit of its pool.
    fn send_acl_packet(&mut self, handle: u16, pkt: &[u8]) -> bool {
        let deadline = Instant::now() + CMD_TIMEOUT;
        let classic = self.is_classic(handle);
        while (if classic { self.bredr_credits } else { self.credits }) == 0 {
            if self.pump(deadline, |_| None::<()>).is_none() && Instant::now() >= deadline {
                warn!("bt: no ACL buffer freed by the controller");
                return false;
            }
        }
        if !self.u.write(pkt, deadline) {
            return false;
        }
        if classic {
            self.bredr_credits -= 1;
        } else {
            self.credits -= 1;
        }
        self.acl_out = self.acl_out.wrapping_add(1);
        match self.outstanding.iter_mut().find(|(h, _)| *h == handle) {
            Some((_, c)) => *c += 1,
            None => self.outstanding.push((handle, 1)),
        }
        true
    }

    /// Sends a synchronous (voice) packet on `handle` (no flow control: the controller takes
    /// them at the link's rate).
    pub fn send_sco(&mut self, handle: u16, data: &[u8]) -> bool {
        let mut out = [0u8; 4 + 255];
        let Some(n) = classic::h4_sco(handle, data, &mut out) else {
            return false;
        };
        self.u.write(&out[..n], Instant::now() + CMD_TIMEOUT)
    }

    /// Sends an L2CAP frame on `cid` of connection `handle`, waiting (bounded) for a buffer
    /// credit. False if it could not be sent.
    pub fn send_l2cap(&mut self, handle: u16, cid: u16, payload: &[u8]) -> bool {
        let mut out = [0u8; 9 + l2cap::MAX_SDU];
        let Some(n) = l2cap::h4_frame(handle, cid, payload, &mut out) else {
            return false;
        };
        if n - 5 > self.acl_len {
            warn!(
                "bt: an L2CAP frame of {} bytes does not fit the controller's buffers",
                n - 5
            );
            return false;
        }
        self.send_acl_packet(handle, &out[..n])
    }

    /// Free controller buffers for ACL data now (LE, classic).
    pub fn credits(&self) -> u16 {
        self.credits
    }

    pub fn classic_credits(&self) -> u16 {
        if self.shared { self.credits } else { self.bredr_credits }
    }

    /// Packets sent on `handle` that the controller has not reported done.
    pub fn in_flight(&self, handle: u16) -> u16 {
        self.outstanding
            .iter()
            .find(|(h, _)| *h == handle)
            .map_or(0, |o| o.1)
    }

    /// A connection ended: its packets still in the controller are gone, credits come back.
    pub fn connection_closed(&mut self, handle: u16) {
        if let Some(i) = self.outstanding.iter().position(|(h, _)| *h == handle) {
            let n = self.outstanding.swap_remove(i).1;
            if self.is_classic(handle) {
                self.bredr_credits += n;
            } else {
                self.credits += n;
            }
        }
        self.classic.retain(|&h| h != handle);
    }

    /// Takes events until `want` returns `Some` or `deadline`; other events and ACL data go to
    /// the inbox. Number Of Completed Packets is handled here (credits). With a `want` that
    /// never matches, returns `None` when the deadline passes or after the first wake-up with
    /// nothing to take.
    fn pump<R>(
        &mut self,
        deadline: Instant,
        mut want: impl FnMut(&HciEvent<'_>) -> Option<R>,
    ) -> Option<R> {
        loop {
            while let Some(p) = self.next_packet() {
                if p.kind == h4::EVENT
                    && let Some(e) = HciEvent::parse(&p.data)
                {
                    if e.code == NUM_COMPLETED_PACKETS {
                        self.completed(e.params);
                        continue;
                    }
                    if let Some(r) = want(&e) {
                        return Some(r);
                    }
                }
                self.inbox.push_back(p);
            }
            if !self.u.wait_rx(deadline) {
                return None;
            }
        }
    }

    /// Takes what arrived into the inbox; waits until something did, a request kicked the
    /// thread, or `deadline`.
    pub fn poll(&mut self, deadline: Instant) {
        self.drain();
        if self.inbox.is_empty() && self.u.wait_rx(deadline) {
            self.drain();
        }
    }

    fn drain(&mut self) {
        while let Some(p) = self.next_packet() {
            if p.kind == h4::EVENT
                && let Some(e) = HciEvent::parse(&p.data)
                && e.code == NUM_COMPLETED_PACKETS
            {
                self.completed(e.params);
                continue;
            }
            self.inbox.push_back(p);
        }
    }

    fn completed(&mut self, p: &[u8]) {
        let n = *p.first().unwrap_or(&0) as usize;
        for i in 0..n {
            let (Some(h), Some(c)) = (vibe_bt_le16(p, 1 + i * 4), vibe_bt_le16(p, 3 + i * 4))
            else {
                break;
            };
            let h = h & 0x0fff;
            let classic = self.is_classic(h);
            if let Some(o) = self.outstanding.iter_mut().find(|(oh, _)| *oh == h) {
                let c = c.min(o.1);
                o.1 -= c;
                if classic {
                    self.bredr_credits += c;
                } else {
                    self.credits += c;
                }
            }
        }
    }

    /// The next whole packet from what the UART received, without waiting.
    fn next_packet(&mut self) -> Option<Packet> {
        loop {
            if self.rx_at == self.rx_len {
                self.rx_at = 0;
                self.rx_len = self.u.read(&mut self.rx);
                if self.rx_len == 0 {
                    return None;
                }
            }
            while self.rx_at < self.rx_len {
                let b = self.rx[self.rx_at];
                self.rx_at += 1;
                if let Push::Packet(p) = self.de.push(b)
                    && (p.kind == h4::EVENT || p.kind == h4::ACL || p.kind == h4::SCO)
                {
                    return Some(Packet {
                        kind: p.kind,
                        data: p.data.to_vec(),
                    });
                }
            }
        }
    }

    /// Forgets everything received (after a reset that changes the chip's state).
    fn flush_rx(&mut self) {
        self.u.discard();
        self.de.reset();
        self.rx_at = 0;
        self.rx_len = 0;
    }

    pub fn dropped(&self) -> u64 {
        self.de.dropped
    }
}

fn vibe_bt_le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}
