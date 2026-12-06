//! The VideoCore's free memory, from its general command service (`GCMD`: what `vcgencmd`
//! talks to): `get_mem reloc` answers `reloc=NNNM`, the relocatable heap where decoders take
//! their picture memory. A decoder started without enough of it never answers again and
//! blocks the firmware's media service until a reboot, so the player asks first.

use vibe_rt::Handle;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vc::{Service, fourcc};

/// Free relocatable memory in bytes, if the firmware says.
pub fn free_reloc(resource: &Handle) -> Option<u64> {
    let svc = Service::open(resource, fourcc(*b"GCMD"), 1, 1).ok()?;
    svc.send(b"get_mem reloc\0").ok()?;
    let reply = svc
        .recv(Some(Instant::now() + Duration::from_secs(1)))
        .ok()?;
    // A little-endian status word, then the text.
    let status = i32::from_le_bytes(reply.get(..4)?.try_into().ok()?);
    let text = core::str::from_utf8(reply.get(4..)?).ok()?;
    let text = text.trim_end_matches('\0').trim();
    if status != 0 {
        return None;
    }
    parse(text)
}

/// What a decoder for a `width x height` stream takes, measured on a Pi 3: 4 MiB when created,
/// then about 9 pictures of the coded size (16 MiB at 720p, 30 MiB at 1080p). Ten pictures
/// and 2 MiB of margin are asked for.
pub fn decoder_need(width: u32, height: u32) -> u64 {
    let picture = crate::decoder::output_size(width, height) as u64;
    (6 << 20) + 10 * picture
}

/// `reloc=123M` (or `K`, or bytes) in bytes.
fn parse(text: &str) -> Option<u64> {
    let v = text.split('=').nth(1)?.trim();
    let (num, mul) = match v.as_bytes().last()? {
        b'M' => (&v[..v.len() - 1], 1 << 20),
        b'K' => (&v[..v.len() - 1], 1 << 10),
        _ => (v, 1),
    };
    num.parse::<u64>().ok().map(|n| n * mul)
}
