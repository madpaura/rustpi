//! The movie box: header, tracks, sample descriptions and sample tables.

use alloc::vec::Vec;

use crate::boxes::{Cursor, FourCc, children, find};
use crate::{Codec, Error, Limits, Movie, Sample, Track, aac, avc, hevc};

pub(crate) fn movie(moov: &[u8], limits: &Limits) -> Result<Movie, Error> {
    let mvhd = find(moov, b"mvhd")?.ok_or(Error::Malformed("no movie header"))?;
    let mut c = Cursor::new(mvhd, "mvhd");
    let (v, _) = c.full()?;
    let (timescale, duration) = if v == 1 {
        c.skip(16)?;
        (c.u32()?, c.u64()?)
    } else {
        c.skip(8)?;
        (c.u32()?, c.u32()? as u64)
    };
    let mut tracks = Vec::new();
    for child in children(moov) {
        let (k, body) = child?;
        match &k.0 {
            b"trak" => {
                if tracks.len() >= limits.max_tracks {
                    return Err(Error::TooLarge("tracks"));
                }
                tracks.push(track(body, timescale, limits)?);
            }
            b"mvex" => return Err(Error::Fragmented),
            _ => {}
        }
    }
    Ok(Movie {
        timescale,
        duration,
        tracks,
    })
}

fn track(trak: &[u8], movie_timescale: u32, limits: &Limits) -> Result<Track, Error> {
    let tkhd = find(trak, b"tkhd")?.ok_or(Error::Malformed("no track header"))?;
    let mut c = Cursor::new(tkhd, "tkhd");
    let (v, _) = c.full()?;
    let id = if v == 1 {
        c.skip(16)?;
        let id = c.u32()?;
        c.skip(4 + 8)?;
        id
    } else {
        c.skip(8)?;
        let id = c.u32()?;
        c.skip(4 + 4)?;
        id
    };
    // reserved 8, layer, alternate group, volume, reserved, matrix (36), then 16.16 sizes.
    c.skip(8 + 2 + 2 + 2 + 2 + 36)?;
    let (width, height) = (c.u32()? >> 16, c.u32()? >> 16);

    let mdia = find(trak, b"mdia")?.ok_or(Error::Malformed("no media box"))?;
    let mdhd = find(mdia, b"mdhd")?.ok_or(Error::Malformed("no media header"))?;
    let mut c = Cursor::new(mdhd, "mdhd");
    let (v, _) = c.full()?;
    let (timescale, duration) = if v == 1 {
        c.skip(16)?;
        (c.u32()?, c.u64()?)
    } else {
        c.skip(8)?;
        (c.u32()?, c.u32()? as u64)
    };
    let hdlr = find(mdia, b"hdlr")?.ok_or(Error::Malformed("no handler"))?;
    let mut c = Cursor::new(hdlr, "hdlr");
    c.full()?;
    c.skip(4)?;
    let handler = FourCc(c.take(4)?.try_into().unwrap_or([0; 4]));

    let minf = find(mdia, b"minf")?.ok_or(Error::Malformed("no media information"))?;
    let stbl = find(minf, b"stbl")?.ok_or(Error::Malformed("no sample table"))?;
    let codec = match &handler.0 {
        b"vide" | b"soun" => sample_entry(stbl)?,
        _ => Codec::Other(handler),
    };
    let offset = edit_offset(trak, movie_timescale, timescale)?;
    let samples = samples(stbl, offset, limits)?;
    Ok(Track {
        id,
        handler,
        timescale,
        duration,
        width: if &handler.0 == b"vide" { width } else { 0 },
        height: if &handler.0 == b"vide" { height } else { 0 },
        codec,
        samples,
    })
}

/// The first sample description: H.264, H.265 or AAC, else its type.
fn sample_entry(stbl: &[u8]) -> Result<Codec, Error> {
    let stsd = find(stbl, b"stsd")?.ok_or(Error::Malformed("no sample description"))?;
    let mut c = Cursor::new(stsd, "stsd");
    c.full()?;
    if c.u32()? == 0 {
        return Err(Error::Malformed("no sample description"));
    }
    let Some(entry) = children(c.rest()).next() else {
        return Err(Error::Malformed("sample description"));
    };
    let (kind, body) = entry?;
    match &kind.0 {
        b"avc1" | b"avc3" => {
            // VisualSampleEntry: 78 bytes of fields, then boxes.
            let mut c = Cursor::new(body, "visual sample entry");
            c.skip(24)?;
            let (w, h) = (c.u16()?, c.u16()?);
            c.skip(50)?;
            let avcc = find(c.rest(), b"avcC")?.ok_or(Error::Malformed("no avcC"))?;
            let mut cfg = avc::AvcConfig::parse(avcc)?;
            cfg.width = w;
            cfg.height = h;
            Ok(Codec::Avc(cfg))
        }
        b"hvc1" | b"hev1" => {
            let mut c = Cursor::new(body, "visual sample entry");
            c.skip(24)?;
            let (w, h) = (c.u16()?, c.u16()?);
            c.skip(50)?;
            let hvcc = find(c.rest(), b"hvcC")?.ok_or(Error::Malformed("no hvcC"))?;
            let mut cfg = hevc::HevcConfig::parse(hvcc)?;
            cfg.in_band = &kind.0 == b"hev1";
            cfg.width = w;
            cfg.height = h;
            Ok(Codec::Hevc(cfg))
        }
        b"mp4a" => {
            // AudioSampleEntry: 28 bytes (QuickTime sound description versions 1 and 2 have
            // 16 and 36 more), then boxes.
            let mut c = Cursor::new(body, "audio sample entry");
            c.skip(8)?;
            let version = c.u16()?;
            c.skip(18)?;
            match version {
                0 => {}
                1 => c.skip(16)?,
                2 => c.skip(36)?,
                _ => return Err(Error::Malformed("sound description version")),
            }
            let boxes = c.rest();
            let esds = match find(boxes, b"esds")? {
                Some(e) => e,
                // QuickTime puts it in a `wave` box.
                None => find(boxes, b"wave")?
                    .and_then(|w| find(w, b"esds").ok().flatten())
                    .ok_or(Error::Malformed("no esds"))?,
            };
            match aac::AacConfig::from_esds(esds)? {
                Some(cfg) => Ok(Codec::Aac(cfg)),
                None => Ok(Codec::Other(kind)),
            }
        }
        _ => Ok(Codec::Other(kind)),
    }
}

/// Media time to subtract from presentation times so the first frame shown is at 0: the first
/// edit's media start, less any leading empty edit (a delay, in movie time).
fn edit_offset(trak: &[u8], movie_ts: u32, media_ts: u32) -> Result<i64, Error> {
    let Some(edts) = find(trak, b"edts")? else {
        return Ok(0);
    };
    let Some(elst) = find(edts, b"elst")? else {
        return Ok(0);
    };
    let mut c = Cursor::new(elst, "elst");
    let (v, _) = c.full()?;
    let n = c.u32()?;
    let mut delay_movie: u64 = 0;
    for _ in 0..n.min(64) {
        let (dur, media_time) = if v == 1 {
            (c.u64()?, c.u64()? as i64)
        } else {
            (c.u32()? as u64, c.u32()? as i32 as i64)
        };
        c.skip(4)?;
        if media_time == -1 {
            delay_movie = delay_movie.saturating_add(dur);
            continue;
        }
        let delay = if movie_ts == 0 {
            0
        } else {
            (delay_movie as u128 * media_ts as u128 / movie_ts as u128) as i64
        };
        return Ok(media_time.saturating_sub(delay));
    }
    Ok(0)
}

/// Run-length tables as (count, value) pairs.
fn runs(c: &mut Cursor<'_>, signed: bool) -> Result<Vec<(u32, i64)>, Error> {
    let n = c.u32()? as usize;
    if n > c.remaining() / 8 {
        return Err(Error::Malformed("table length"));
    }
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let count = c.u32()?;
        let raw = c.u32()?;
        v.push((
            count,
            if signed {
                raw as i32 as i64
            } else {
                raw as i64
            },
        ));
    }
    Ok(v)
}

fn samples(stbl: &[u8], pts_offset: i64, limits: &Limits) -> Result<Vec<Sample>, Error> {
    // Sizes.
    let mut sizes: Vec<u32> = Vec::new();
    let mut fixed: Option<u32> = None;
    let count: usize;
    if let Some(stsz) = find(stbl, b"stsz")? {
        let mut c = Cursor::new(stsz, "stsz");
        c.full()?;
        let size = c.u32()?;
        count = c.u32()? as usize;
        if count > limits.max_samples {
            return Err(Error::TooLarge("samples"));
        }
        if size != 0 {
            fixed = Some(size);
        } else {
            if count > c.remaining() / 4 {
                return Err(Error::Malformed("stsz"));
            }
            sizes.reserve_exact(count);
            for _ in 0..count {
                sizes.push(c.u32()?);
            }
        }
    } else if let Some(stz2) = find(stbl, b"stz2")? {
        let mut c = Cursor::new(stz2, "stz2");
        c.full()?;
        c.skip(3)?;
        let bits = c.u8()?;
        count = c.u32()? as usize;
        if count > limits.max_samples || !matches!(bits, 4 | 8 | 16) {
            return Err(Error::Malformed("stz2"));
        }
        if count.saturating_mul(bits as usize).div_ceil(8) > c.remaining() {
            return Err(Error::Malformed("stz2"));
        }
        sizes.reserve_exact(count);
        let data = c.rest();
        for i in 0..count {
            let v = match bits {
                4 => {
                    let b = *data.get(i / 2).ok_or(Error::Malformed("stz2"))?;
                    (if i % 2 == 0 { b >> 4 } else { b & 0xf }) as u32
                }
                8 => *data.get(i).ok_or(Error::Malformed("stz2"))? as u32,
                _ => {
                    let b = data.get(2 * i..2 * i + 2).ok_or(Error::Malformed("stz2"))?;
                    u16::from_be_bytes([b[0], b[1]]) as u32
                }
            };
            sizes.push(v);
        }
    } else {
        return Err(Error::Malformed("no sample sizes"));
    }
    let size_of = |i: usize| fixed.unwrap_or_else(|| sizes[i]);

    // Chunk offsets.
    let mut chunks: Vec<u64> = Vec::new();
    if let Some(stco) = find(stbl, b"stco")? {
        let mut c = Cursor::new(stco, "stco");
        c.full()?;
        let n = c.u32()? as usize;
        if n > c.remaining() / 4 {
            return Err(Error::Malformed("stco"));
        }
        chunks.reserve_exact(n);
        for _ in 0..n {
            chunks.push(c.u32()? as u64);
        }
    } else if let Some(co64) = find(stbl, b"co64")? {
        let mut c = Cursor::new(co64, "co64");
        c.full()?;
        let n = c.u32()? as usize;
        if n > c.remaining() / 8 {
            return Err(Error::Malformed("co64"));
        }
        chunks.reserve_exact(n);
        for _ in 0..n {
            chunks.push(c.u64()?);
        }
    } else if count > 0 {
        return Err(Error::Malformed("no chunk offsets"));
    }

    // Samples per chunk: (first chunk, samples per chunk).
    let mut stsc: Vec<(u32, u32)> = Vec::new();
    if let Some(b) = find(stbl, b"stsc")? {
        let mut c = Cursor::new(b, "stsc");
        c.full()?;
        let n = c.u32()? as usize;
        if n > c.remaining() / 12 {
            return Err(Error::Malformed("stsc"));
        }
        for _ in 0..n {
            let first = c.u32()?;
            let per = c.u32()?;
            c.skip(4)?;
            if first == 0 || stsc.last().is_some_and(|l| l.0 >= first) {
                return Err(Error::Malformed("stsc order"));
            }
            stsc.push((first, per));
        }
    }

    let mut out: Vec<Sample> = Vec::with_capacity(count);
    // Offsets: walk chunks.
    let mut k = 0usize; // stsc entry
    'chunks: for (ci, &chunk_off) in chunks.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        while k + 1 < stsc.len() && stsc[k + 1].0 <= chunk_no {
            k += 1;
        }
        let per = stsc.get(k).map_or(0, |e| e.1);
        let mut off = chunk_off;
        for _ in 0..per {
            if out.len() == count {
                break 'chunks;
            }
            let size = size_of(out.len());
            out.push(Sample {
                offset: off,
                size,
                dts: 0,
                pts: 0,
                sync: true,
            });
            off = off
                .checked_add(size as u64)
                .ok_or(Error::Malformed("offset"))?;
        }
    }
    if out.len() != count {
        return Err(Error::Malformed("chunks hold fewer samples than sizes"));
    }

    // Decode times.
    let stts = find(stbl, b"stts")?.ok_or(Error::Malformed("no time-to-sample"))?;
    let mut c = Cursor::new(stts, "stts");
    c.full()?;
    let mut t: u64 = 0;
    let mut i = 0usize;
    for (n, delta) in runs(&mut c, false)? {
        for _ in 0..n {
            if i == count {
                break;
            }
            out[i].dts = t;
            t = t.saturating_add(delta as u64);
            i += 1;
        }
    }
    // A short table: the last delta carries on (as players do).
    let last = if i > 1 {
        out[i - 1].dts - out[i - 2].dts
    } else {
        0
    };
    while i < count {
        out[i].dts = if i == 0 { 0 } else { out[i - 1].dts + last };
        i += 1;
    }

    // Composition offsets.
    let mut i = 0usize;
    if let Some(ctts) = find(stbl, b"ctts")? {
        let mut c = Cursor::new(ctts, "ctts");
        let (v, _) = c.full()?;
        for (n, off) in runs(&mut c, v == 1)? {
            for _ in 0..n {
                if i == count {
                    break;
                }
                out[i].pts = off;
                i += 1;
            }
        }
    }
    for s in &mut out {
        s.pts = (s.dts as i64)
            .saturating_add(s.pts)
            .saturating_sub(pts_offset);
    }

    // Key frames (absent: every sample is one).
    if let Some(stss) = find(stbl, b"stss")? {
        let mut c = Cursor::new(stss, "stss");
        c.full()?;
        let n = c.u32()? as usize;
        if n > c.remaining() / 4 {
            return Err(Error::Malformed("stss"));
        }
        out.iter_mut().for_each(|s| s.sync = false);
        for _ in 0..n {
            let idx = c.u32()? as usize;
            if let Some(s) = idx.checked_sub(1).and_then(|j| out.get_mut(j)) {
                s.sync = true;
            }
        }
    }
    Ok(out)
}
