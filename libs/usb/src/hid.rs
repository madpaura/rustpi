//! HID report descriptors and report decoding into Linux evdev events.
//!
//! The descriptor is parsed once into a flat list of *input fields* (only those we can turn into
//! events: keyboard keys, buttons, X/Y/wheel/pan). Decoding a report is then a walk over that
//! list. Everything is fixed-capacity so the decoder can run in interrupt context.

use core::cell::Cell;

/// evdev event types and codes (Linux numbering), so the kernel can forward them unchanged.
pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const BTN_LEFT: u16 = 0x110;

const MAX_FIELDS: usize = 48;
const MAX_USAGES: usize = 16;
const MAX_IDS: usize = 8;
const PUSH_DEPTH: usize = 4;

// Usage pages / usages we decode.
const PAGE_DESKTOP: u32 = 0x01;
const PAGE_KEYS: u32 = 0x07;
const PAGE_BUTTON: u32 = 0x09;
const PAGE_CONSUMER: u32 = 0x0c;
const USAGE_X: u32 = 0x30;
const USAGE_Y: u32 = 0x31;
const USAGE_WHEEL: u32 = 0x38;
const USAGE_AC_PAN: u32 = 0x238;

// Field flag bits (a subset of the Input item's data bits, same positions).
const F_CONST: u8 = 1;
const F_VARIABLE: u8 = 2;
const F_RELATIVE: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Keyboard,
    /// Relative pointer.
    Mouse,
    /// Absolute pointer.
    Tablet,
    Other,
}

/// A Linux `struct input_event` without the timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidError {
    /// An item or its data runs past the end of the descriptor.
    Truncated,
    /// More input fields or report ids than the fixed capacity.
    TooManyFields,
    /// Malformed item (bad push/pop/collection nesting, report id 0, ...).
    BadItem,
    /// Valid but beyond what we handle (fields over 32 bits, reports over 8 KiB).
    Unsupported,
}

/// One non-constant Input main item. `usages` holds `(page << 16) | usage`.
#[derive(Clone, Copy, Debug)]
struct Field {
    report_id: u8,
    /// Bit offset within the report body (after the report id byte).
    offset: u16,
    size: u8,
    count: u16,
    flags: u8,
    lmin: i32,
    lmax: i32,
    nusage: u8,
    usages: [u32; MAX_USAGES],
    /// Usage Minimum/Maximum range, which replaces the list (big ranges would not fit in it).
    range: Option<(u32, u32)>,
}

impl Field {
    const EMPTY: Field = Field {
        report_id: 0,
        offset: 0,
        size: 0,
        count: 0,
        flags: 0,
        lmin: 0,
        lmax: 0,
        nusage: 0,
        usages: [0; MAX_USAGES],
        range: None,
    };

    /// Usage of the `i`th element. When there are fewer usages than elements the last one repeats
    /// (HID 1.11 6.2.2.8); a range simply runs out.
    fn usage_at(&self, i: usize) -> Option<u32> {
        if let Some((min, max)) = self.range {
            let u = min.checked_add(u32::try_from(i).ok()?)?;
            return (u <= max).then_some(u);
        }
        let n = usize::from(self.nusage);
        if n == 0 {
            return None;
        }
        self.usages.get(i.min(n - 1)).copied()
    }

    fn has_usage(&self, u: u32) -> bool {
        match self.range {
            Some((min, max)) => (min..=max).contains(&u),
            None => self.usages[..usize::from(self.nusage)].contains(&u),
        }
    }

    fn page(&self) -> u32 {
        let first = match self.range {
            Some((min, _)) => min,
            None => self.usages[0],
        };
        first >> 16
    }

    fn is_relative(&self) -> bool {
        self.flags & F_RELATIVE != 0
    }
}

fn interesting(u: u32) -> bool {
    matches!(
        (u >> 16, u & 0xffff),
        (PAGE_KEYS | PAGE_BUTTON, _)
            | (PAGE_DESKTOP, USAGE_X | USAGE_Y | USAGE_WHEEL)
            | (PAGE_CONSUMER, USAGE_AC_PAN)
    )
}

#[derive(Clone, Copy)]
struct Global {
    page: u32,
    lmin: i32,
    lmax_raw: u32,
    lmax_bytes: u8,
    size: u32,
    count: u32,
    report_id: u8,
}

struct Local {
    usages: [u32; MAX_USAGES],
    n: usize,
    min: Option<u32>,
    max: Option<u32>,
}

impl Local {
    const EMPTY: Local = Local {
        usages: [0; MAX_USAGES],
        n: 0,
        min: None,
        max: None,
    };
}

fn sign_extend(raw: u32, bytes: u8) -> i32 {
    let bits = u32::from(bytes) * 8;
    if bits == 0 || bits >= 32 {
        return raw as i32;
    }
    let shift = 32 - bits;
    ((raw << shift) as i32) >> shift
}

/// A parsed report descriptor.
#[derive(Clone, Debug)]
pub struct ReportDescriptor {
    fields: [Field; MAX_FIELDS],
    nfields: usize,
    /// Input report body length in bits per report id (id 0 when ids are not used).
    ids: [(u8, u32); MAX_IDS],
    nids: usize,
    uses_ids: bool,
    /// (usage page, usage) of the first top-level Application collection.
    top: Option<(u16, u16)>,
}

/// HID 1.11 appendix B.1 boot keyboard.
pub const BOOT_KEYBOARD: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

/// HID 1.11 appendix B.2 boot mouse (3 buttons, relative 8-bit X and Y).
pub const BOOT_MOUSE: [u8; 50] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x02, 0x81, 0x06,
    0xc0, 0xc0,
];

impl ReportDescriptor {
    fn empty() -> Self {
        ReportDescriptor {
            fields: [Field::EMPTY; MAX_FIELDS],
            nfields: 0,
            ids: [(0, 0); MAX_IDS],
            nids: 0,
            uses_ids: false,
            top: None,
        }
    }

    pub fn boot_keyboard() -> Self {
        Self::parse(&BOOT_KEYBOARD).unwrap_or_else(|_| Self::empty())
    }

    pub fn boot_mouse() -> Self {
        Self::parse(&BOOT_MOUSE).unwrap_or_else(|_| Self::empty())
    }

    fn fields(&self) -> &[Field] {
        &self.fields[..self.nfields]
    }

    /// Runs the HID global/local/main state machine over short items. Long items are skipped.
    /// Output and Feature items live in other reports, so they do not move input offsets and are
    /// not recorded.
    pub fn parse(b: &[u8]) -> Result<Self, HidError> {
        let mut d = Self::empty();
        let mut g = Global {
            page: 0,
            lmin: 0,
            lmax_raw: 0,
            lmax_bytes: 0,
            size: 0,
            count: 0,
            report_id: 0,
        };
        let mut stack = [g; PUSH_DEPTH];
        let mut sp = 0usize;
        let mut l = Local::EMPTY;
        let mut depth = 0u32;
        let mut pos = 0usize;

        while pos < b.len() {
            let head = b[pos];
            pos += 1;
            if head == 0xfe {
                // Long item: bDataSize, bLongItemTag, data.
                let len = usize::from(*b.get(pos).ok_or(HidError::Truncated)?);
                pos += 2 + len;
                if pos > b.len() {
                    return Err(HidError::Truncated);
                }
                continue;
            }
            let nbytes = [0usize, 1, 2, 4][usize::from(head & 3)];
            let data_bytes = b.get(pos..pos + nbytes).ok_or(HidError::Truncated)?;
            pos += nbytes;
            let mut data = 0u32;
            for (i, byte) in data_bytes.iter().enumerate() {
                data |= u32::from(*byte) << (8 * i);
            }
            let tag = head >> 4;
            match (head >> 2) & 3 {
                0 => {
                    match tag {
                        0x8 => d.input(&g, &l, data)?,
                        0xa => {
                            if depth == 0 && d.top.is_none() && data == 1 {
                                let u = if l.n > 0 {
                                    l.usages[0]
                                } else {
                                    l.min.unwrap_or(0)
                                };
                                d.top = Some(((u >> 16) as u16, u as u16));
                            }
                            depth = depth.saturating_add(1);
                        }
                        0xc => depth = depth.checked_sub(1).ok_or(HidError::BadItem)?,
                        _ => {}
                    }
                    l = Local::EMPTY;
                }
                1 => match tag {
                    0x0 => g.page = data & 0xffff,
                    0x1 => g.lmin = sign_extend(data, nbytes as u8),
                    0x2 => {
                        g.lmax_raw = data;
                        g.lmax_bytes = nbytes as u8;
                    }
                    0x7 => g.size = data,
                    0x8 => {
                        if data == 0 || data > 0xff {
                            return Err(HidError::BadItem);
                        }
                        g.report_id = data as u8;
                        d.uses_ids = true;
                    }
                    0x9 => g.count = data,
                    0xa => {
                        *stack.get_mut(sp).ok_or(HidError::BadItem)? = g;
                        sp += 1;
                    }
                    0xb => {
                        sp = sp.checked_sub(1).ok_or(HidError::BadItem)?;
                        g = stack[sp];
                    }
                    _ => {}
                },
                2 => {
                    // Usages with a 4-byte payload carry their own page.
                    let full = if nbytes == 4 {
                        data
                    } else {
                        g.page << 16 | (data & 0xffff)
                    };
                    match tag {
                        0x0 => {
                            if let Some(slot) = l.usages.get_mut(l.n) {
                                *slot = full;
                                l.n += 1;
                            }
                        }
                        0x1 => l.min = Some(full),
                        0x2 => l.max = Some(full),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(d)
    }

    /// Handles an Input main item: account its bits and, if it is useful, record a field.
    fn input(&mut self, g: &Global, l: &Local, flags: u32) -> Result<(), HidError> {
        let bits = u64::from(g.size) * u64::from(g.count);
        if bits == 0 {
            return Ok(());
        }
        let slot = match self.ids[..self.nids]
            .iter()
            .position(|e| e.0 == g.report_id)
        {
            Some(s) => s,
            None => {
                if self.nids == MAX_IDS {
                    return Err(HidError::TooManyFields);
                }
                self.ids[self.nids] = (g.report_id, 0);
                self.nids += 1;
                self.nids - 1
            }
        };
        let offset = self.ids[slot].1;
        let end = u64::from(offset) + bits;
        // 8 KiB is far beyond any real input report and keeps offsets in u16 arithmetic.
        if end > 0xffff {
            return Err(HidError::Unsupported);
        }
        self.ids[slot].1 = end as u32;
        if flags & u32::from(F_CONST) != 0 {
            return Ok(());
        }

        let mut f = Field::EMPTY;
        let have_range = match (l.min, l.max) {
            (Some(min), Some(max)) => {
                f.range = Some((min, max));
                true
            }
            _ => false,
        };
        let n = l.n.min(MAX_USAGES);
        f.usages[..n].copy_from_slice(&l.usages[..n]);
        f.nusage = n as u8;
        let useful = if have_range {
            f.range.is_some_and(|(min, _)| {
                interesting(min) || matches!(min >> 16, PAGE_DESKTOP | PAGE_CONSUMER)
            })
        } else {
            l.usages[..n].iter().any(|&u| interesting(u))
        };
        if !useful {
            return Ok(());
        }
        if g.size > 32 {
            return Err(HidError::Unsupported);
        }
        if self.nfields == MAX_FIELDS {
            return Err(HidError::TooManyFields);
        }
        f.report_id = g.report_id;
        f.offset = offset as u16;
        f.size = g.size as u8;
        f.count = g.count.min(0xffff) as u16;
        f.flags = (flags & 7) as u8;
        f.lmin = g.lmin;
        // Unsigned maximum unless the minimum is negative (`15 00 25 ff` means 0..255).
        f.lmax = if g.lmin < 0 {
            sign_extend(g.lmax_raw, g.lmax_bytes)
        } else {
            i32::try_from(g.lmax_raw).unwrap_or(i32::MAX)
        };
        self.fields[self.nfields] = f;
        self.nfields += 1;
        Ok(())
    }

    fn id_bits(&self, id: u8) -> Option<u32> {
        self.ids[..self.nids]
            .iter()
            .find(|e| e.0 == id)
            .map(|e| e.1)
    }

    /// `(relative seen, absolute seen)` for a Generic Desktop axis.
    fn axis_modes(&self, usage: u32) -> (bool, bool) {
        let u = PAGE_DESKTOP << 16 | usage;
        let mut modes = (false, false);
        for f in self
            .fields()
            .iter()
            .filter(|f| f.has_usage(u) && f.flags & F_VARIABLE != 0)
        {
            if f.is_relative() {
                modes.0 = true;
            } else {
                modes.1 = true;
            }
        }
        modes
    }

    /// Device kind from the first top-level application collection.
    /// Whether reports start with a report id byte (BLE HID reports arrive without it: the
    /// host puts it back from the report's reference).
    pub fn uses_ids(&self) -> bool {
        self.uses_ids
    }

    pub fn role(&self) -> Role {
        match self.top {
            Some((0x01, 0x06 | 0x07)) => Role::Keyboard,
            Some((0x01, 0x01 | 0x02)) => {
                let x = self.axis_modes(USAGE_X);
                let y = self.axis_modes(USAGE_Y);
                if (x.1 || y.1) && !(x.0 || y.0) {
                    Role::Tablet
                } else {
                    Role::Mouse
                }
            }
            _ => Role::Other,
        }
    }

    /// Logical minimum/maximum of absolute X (`axis` 0) or Y (1): the kernel scales to the screen.
    pub fn abs_range(&self, axis: u16) -> Option<(i32, i32)> {
        let usage = match axis {
            0 => USAGE_X,
            1 => USAGE_Y,
            _ => return None,
        };
        let u = PAGE_DESKTOP << 16 | usage;
        self.fields()
            .iter()
            .find(|f| f.has_usage(u) && f.flags & F_VARIABLE != 0 && !f.is_relative())
            .map(|f| (f.lmin, f.lmax))
    }

    pub fn uses_report_ids(&self) -> bool {
        self.uses_ids
    }

    /// Largest input report in bytes, including the report id byte when ids are used.
    pub fn max_input_report_len(&self) -> usize {
        let prefix = usize::from(self.uses_ids);
        self.ids[..self.nids]
            .iter()
            .map(|e| prefix + (e.1 as usize).div_ceil(8))
            .max()
            .unwrap_or(0)
    }
}

/// Reads `size` bits (<= 32) at `bit_off`, LSB first across bytes. Out-of-range bits read as 0.
fn extract(data: &[u8], bit_off: usize, size: u32, signed: bool) -> i32 {
    let mut v = 0u32;
    for i in 0..size as usize {
        let at = bit_off + i;
        let bit = data.get(at / 8).map_or(0, |b| (b >> (at % 8)) & 1);
        v |= u32::from(bit) << i;
    }
    if signed {
        sign_extend_bits(v, size)
    } else {
        v as i32
    }
}

fn sign_extend_bits(v: u32, bits: u32) -> i32 {
    if bits == 0 || bits >= 32 {
        return v as i32;
    }
    let shift = 32 - bits;
    ((v << shift) as i32) >> shift
}

fn bit_get(map: &[u8; 32], i: usize) -> bool {
    map.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 != 0)
}

fn bit_set(map: &mut [u8; 32], i: usize) {
    if let Some(b) = map.get_mut(i / 8) {
        *b |= 1 << (i % 8);
    }
}

/// Turns reports into events by diffing against the previous report: keyboards report the *set*
/// of held keys, and evdev wants press/release edges.
#[derive(Clone, Debug, Default)]
pub struct Decoder {
    /// Keyboard usages currently held.
    keys: [u8; 32],
    /// Buttons 1..=5 currently held (bit n-1).
    buttons: u8,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes one interrupt-IN report (with the leading report id byte when the descriptor uses
    /// ids), calling `out` per evdev event, then once with `SYN_REPORT` if anything was emitted.
    /// Returns the event count including the SYN. Unknown ids and short reports yield 0.
    pub fn decode(
        &mut self,
        d: &ReportDescriptor,
        report: &[u8],
        out: &mut impl FnMut(Event),
    ) -> usize {
        let (id, body) = if d.uses_ids {
            match report.split_first() {
                Some((&id, rest)) => (id, rest),
                None => return 0,
            }
        } else {
            (0, report)
        };
        let Some(bits) = d.id_bits(id) else { return 0 };
        if body.len() < (bits as usize).div_ceil(8) {
            return 0;
        }

        let mut keys = [0u8; 32];
        let (mut has_keys, mut has_buttons) = (false, false);
        let mut buttons = 0u8;
        let (mut rx, mut ry, mut wheel, mut pan) = (0i32, 0i32, 0i32, 0i32);
        let (mut ax, mut ay) = (None, None);

        for f in d.fields().iter().filter(|f| f.report_id == id) {
            let signed = f.lmin < 0;
            let size = u32::from(f.size);
            for i in 0..usize::from(f.count) {
                let off = usize::from(f.offset) + i * usize::from(f.size);
                let v = extract(body, off, size, signed);
                if f.flags & F_VARIABLE == 0 {
                    // Array: the value *selects* a usage; only keyboard arrays are decoded.
                    if f.page() != PAGE_KEYS {
                        break;
                    }
                    has_keys = true;
                    let base = f.range.map_or(0, |(min, _)| i64::from(min & 0xffff));
                    let usage = base + i64::from(v) - i64::from(f.lmin);
                    match usage {
                        0 => {}
                        // ErrorRollOver, POSTFail, Undefined: the report is not a real key
                        // state, so keep the previous one.
                        1..=3 => return 0,
                        _ => {
                            if let Ok(u) = usize::try_from(usage) {
                                bit_set(&mut keys, u);
                            }
                        }
                    }
                    continue;
                }
                let Some(u) = f.usage_at(i) else { continue };
                match (u >> 16, u & 0xffff) {
                    (PAGE_KEYS, k) => {
                        has_keys = true;
                        if v != 0 {
                            bit_set(&mut keys, k as usize);
                        }
                    }
                    (PAGE_BUTTON, n @ 1..=5) => {
                        has_buttons = true;
                        if v != 0 {
                            buttons |= 1 << (n - 1);
                        }
                    }
                    (PAGE_DESKTOP, USAGE_X) if f.is_relative() => rx = rx.saturating_add(v),
                    (PAGE_DESKTOP, USAGE_Y) if f.is_relative() => ry = ry.saturating_add(v),
                    (PAGE_DESKTOP, USAGE_X) => ax = Some(v),
                    (PAGE_DESKTOP, USAGE_Y) => ay = Some(v),
                    (PAGE_DESKTOP, USAGE_WHEEL) if f.is_relative() => {
                        wheel = wheel.saturating_add(v)
                    }
                    (PAGE_CONSUMER, USAGE_AC_PAN) if f.is_relative() => pan = pan.saturating_add(v),
                    _ => {}
                }
            }
        }

        let n = Cell::new(0usize);
        let mut emit = |ev_type: u16, code: u16, value: i32| {
            out(Event {
                ev_type,
                code,
                value,
            });
            n.set(n.get() + 1);
        };
        if has_keys {
            // Releases first so a key swap never shows two keys down that are not both held.
            for released in [true, false] {
                for u in 0..256usize {
                    let (was, now) = (bit_get(&self.keys, u), bit_get(&keys, u));
                    if was != now
                        && now != released
                        && let Some(code) = u16::try_from(u).ok().and_then(key_code)
                    {
                        emit(EV_KEY, code, i32::from(now));
                    }
                }
            }
            self.keys = keys;
        }
        if has_buttons {
            for b in 0..5u16 {
                let (was, now) = (self.buttons >> b & 1 != 0, buttons >> b & 1 != 0);
                if was != now {
                    emit(EV_KEY, BTN_LEFT + b, i32::from(now));
                }
            }
            self.buttons = buttons;
        }
        for (code, v) in [
            (REL_X, rx),
            (REL_Y, ry),
            (REL_WHEEL, wheel),
            (REL_HWHEEL, pan),
        ] {
            if v != 0 {
                emit(EV_REL, code, v);
            }
        }
        if let Some(v) = ax {
            emit(EV_ABS, ABS_X, v);
        }
        if let Some(v) = ay {
            emit(EV_ABS, ABS_Y, v);
        }
        if n.get() > 0 {
            emit(EV_SYN, SYN_REPORT, 0);
        }
        n.get()
    }

    /// Releases everything held (the device was unplugged) so no key or button sticks.
    pub fn reset(&mut self, out: &mut impl FnMut(Event)) -> usize {
        let n = Cell::new(0usize);
        let mut emit = |ev_type: u16, code: u16| {
            out(Event {
                ev_type,
                code,
                value: 0,
            });
            n.set(n.get() + 1);
        };
        for u in 0..256usize {
            if bit_get(&self.keys, u)
                && let Some(code) = u16::try_from(u).ok().and_then(key_code)
            {
                emit(EV_KEY, code);
            }
        }
        for b in 0..5u16 {
            if self.buttons >> b & 1 != 0 {
                emit(EV_KEY, BTN_LEFT + b);
            }
        }
        if n.get() > 0 {
            emit(EV_SYN, SYN_REPORT);
        }
        *self = Self::default();
        n.get()
    }
}

/// USB HID keyboard usage (page 0x07) to Linux `KEY_*`: Linux's `hid_keyboard[]` table
/// (drivers/hid/hid-input.c) up to the modifiers at 0xe7. 0 marks "no mapping".
#[rustfmt::skip]
const KEYS: [u8; 0xe8] = [
      0,  0,  0,  0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38,
     50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44,  2,  3,
      4,  5,  6,  7,  8,  9, 10, 11, 28,  1, 14, 15, 57, 12, 13, 26,
     27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64,
     65, 66, 67, 68, 87, 88, 99, 70,119,110,102,104,111,107,109,106,
    105,108,103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71,
     72, 73, 82, 83, 86,127,116,117,183,184,185,186,187,188,189,190,
    191,192,193,194,134,138,130,132,128,129,131,137,133,135,136,113,
    115,114,  0,  0,  0,121,  0, 89, 93,124, 92, 94, 95,  0,  0,  0,
    122,123, 90, 91, 85,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,179,180,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
      0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,  0,
     29, 42, 56,125, 97, 54,100,126,
];

pub fn key_code(usage: u16) -> Option<u16> {
    match KEYS.get(usize::from(usage)) {
        Some(&c) if c != 0 => Some(u16::from(c)),
        _ => None,
    }
}
