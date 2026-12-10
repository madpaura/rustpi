//! Commands, requests, errors, and the [`Host`] trait a controller driver implements.

/// What a command answers with. The kind decides the controller's flags: whether a response is
/// expected, its length, whether its CRC7 is checked, whether the card signals busy on DAT0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resp {
    /// No response (CMD0).
    None,
    /// 48 bits: card status.
    R1,
    /// R1, then the card holds DAT0 low while busy (CMD7, CMD12, eMMC CMD6).
    R1b,
    /// 136 bits: CID or CSD.
    R2,
    /// 48 bits: OCR, without a valid CRC7 (ACMD41, CMD1).
    R3,
    /// 48 bits: new RCA and status bits (SD CMD3).
    R6,
    /// 48 bits: interface condition echo (SD CMD8).
    R7,
}

impl Resp {
    pub fn present(self) -> bool {
        self != Resp::None
    }

    /// 136-bit response.
    pub fn long(self) -> bool {
        self == Resp::R2
    }

    /// Whether the response's CRC7 is meaningful (R3 carries all ones there).
    pub fn crc(self) -> bool {
        !matches!(self, Resp::None | Resp::R3)
    }

    /// Busy signalling on DAT0 after the response.
    pub fn busy(self) -> bool {
        self == Resp::R1b
    }
}

/// One command: index (0..=63), argument, response kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub index: u8,
    pub arg: u32,
    pub resp: Resp,
}

impl Command {
    pub const fn new(index: u8, arg: u32, resp: Resp) -> Command {
        Command { index, arg, resp }
    }

    /// CMD12 STOP_TRANSMISSION, the stop of every multi-block transfer here.
    pub const STOP: Command = Command::new(12, 0, Resp::R1b);
}

/// A data phase's buffer: read from the card into it, or written to the card from it.
#[derive(Debug)]
pub enum Buf<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// A data phase: `len / block_size` blocks of `block_size` bytes (8 for the SCR, 64 for the SD
/// switch status, 512 for everything else).
#[derive(Debug)]
pub struct Data<'a> {
    pub buf: Buf<'a>,
    pub block_size: u32,
}

impl Data<'_> {
    pub fn len(&self) -> usize {
        match &self.buf {
            Buf::Read(b) => b.len(),
            Buf::Write(b) => b.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn blocks(&self) -> u32 {
        (self.len() / self.block_size.max(1) as usize) as u32
    }

    pub fn is_write(&self) -> bool {
        matches!(self.buf, Buf::Write(_))
    }
}

/// What a host runs as one unit: the command, its data phase if any, then `stop` if given. A
/// host sends `stop` after a failed data phase too (the card may still be sending or
/// receiving), and reports the first error.
#[derive(Debug)]
pub struct Request<'a> {
    pub cmd: Command,
    pub data: Option<Data<'a>>,
    pub stop: Option<Command>,
}

impl Request<'_> {
    pub fn plain(cmd: Command) -> Request<'static> {
        Request {
            cmd,
            data: None,
            stop: None,
        }
    }
}

/// Why a command, a transfer or an initialisation step failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No response: no card, or a card that does not know the command in its state.
    NoResponse,
    /// The response's CRC7 or end bit was wrong.
    ResponseCrc,
    /// A data block's CRC16 (read) or the card's CRC status (write) was wrong.
    DataCrc,
    /// The data phase did not complete in time.
    DataTimeout,
    /// The card stayed busy (DAT0 low, or CMD13 not ready) past its time.
    Busy,
    /// The controller misbehaved (never finished, descriptor error...): its status register.
    Controller(u32),
    /// The card's R1 status reported an error (the bits).
    CardStatus(u32),
    /// An answer that makes no sense (the 32-bit payload).
    BadResponse(u32),
    /// A block address beyond the card or beyond 32 bits.
    OutOfRange,
    /// The host refused the transfer before sending anything (a write outside what it allows).
    WriteProtected,
    /// The host could not get memory for the transfer.
    NoMemory,
    /// Something this library or the card does not support (what, in words).
    Unsupported(&'static str),
}

/// A controller, as the protocol code needs it.
///
/// Before [`crate::init::init_sd`] or [`crate::init::init_mmc`] the host must be at the
/// identification clock (at most 400 kHz), 1-bit bus, signalling voltage as the board fixes
/// it; the card powered.
pub trait Host {
    /// Runs one request (see [`Request`]). Returns the command's response: a 48-bit one in
    /// `[0]`, a 136-bit one as `[0]` = bits 31..0 ... `[3]` = bits 127..96 (CRC7 in bits 7..1).
    fn request(&mut self, req: Request<'_>) -> Result<[u32; 4], Error>;
    /// Sets the card clock to at most `hz`; returns the rate actually set.
    fn set_clock(&mut self, hz: u32) -> u32;
    /// Sets the host's data bus width (1, 4 or 8 lines).
    fn set_bus_width(&mut self, bits: u8);
    /// Sleeps at least `us` microseconds (never a busy wait in a kernel).
    fn delay_us(&mut self, us: u32);
    /// A monotonic time in microseconds.
    fn now_us(&mut self) -> u64;
    /// Largest number of blocks one request may carry.
    fn max_blocks(&self) -> u32;
}

/// Sends one command without data.
pub fn cmd<H: Host + ?Sized>(
    h: &mut H,
    index: u8,
    arg: u32,
    resp: Resp,
) -> Result<[u32; 4], Error> {
    h.request(Request::plain(Command::new(index, arg, resp)))
}

/// Sends an application command: CMD55 with the card's RCA, then `index`.
pub fn acmd<H: Host + ?Sized>(
    h: &mut H,
    rca: u16,
    index: u8,
    arg: u32,
    resp: Resp,
) -> Result<[u32; 4], Error> {
    cmd(h, 55, (rca as u32) << 16, Resp::R1)?;
    cmd(h, index, arg, resp)
}

/// Repeats `f` until it gives `Some` or `timeout_us` passed (then one last try, so a slow
/// host cannot time out a ready card). The first 200 us are polled back to back (a command
/// itself takes tens of microseconds), then `period_us` sleeps between tries: a slow card
/// costs sleeps, never a spinning CPU.
pub fn poll<H: Host + ?Sized, T>(
    h: &mut H,
    timeout_us: u64,
    period_us: u32,
    mut f: impl FnMut(&mut H) -> Option<T>,
) -> Option<T> {
    let start = h.now_us();
    loop {
        if let Some(v) = f(h) {
            return Some(v);
        }
        let waited = h.now_us().saturating_sub(start);
        if waited > timeout_us {
            return f(h);
        }
        if waited > 200 {
            h.delay_us(period_us.max(1));
        }
    }
}
