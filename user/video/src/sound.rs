//! Sound: a thread that feeds the firmware's audio output ([`vibe_rt::audio`]) a few blocks
//! ahead and publishes what is being heard — the playback clock the pictures follow (A/V
//! sync). Sources: a WAV file (16-bit PCM), or a movie's AAC track decoded by `vibe_aac`.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_mp4::Source;
use vibe_rt::Handle;
use vibe_rt::audio::{Dest, Output};
use vibe_rt::time::{Duration, Instant};

use crate::player::{FileSource, Info, Shared};

/// The format and the samples' place in a WAV file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wav {
    pub rate: u32,
    pub channels: u32,
    pub data_offset: u64,
    pub data_len: u64,
}

/// A playing output that reports no progress for this long has stopped (seen on a Pi 3 with
/// the window being maximized and minimized): it is restarted from what was heard.
const STALL: Duration = Duration::from_millis(1000);

/// Logs a stalled output (the first few) and the firmware's underrun reports as they grow.
fn check_output(out: &mut Output, underruns: &mut u32, stalls: &mut u32) -> bool {
    let u = out.underruns();
    if u != *underruns {
        if *underruns < 10 {
            vibe_rt::println!("video: sound ran dry ({} time(s) so far)", u);
        }
        *underruns = u;
    }
    let stalled = out.stalled();
    if stalled < STALL {
        return false;
    }
    *stalls += 1;
    if *stalls <= 10 {
        vibe_rt::println!(
            "video: sound stalled: {} frame(s) waiting, no progress for {} ms: restarting it",
            out.latency_frames(),
            stalled.as_millis()
        );
    }
    true
}

/// The desktop's sound settings: where it goes, and its attenuation.
type Sound = (Dest, i32);

/// Opens the output with the desktop's sound settings.
fn open_output(
    resource: &Handle,
    rate: u32,
    channels: u32,
    sound: Sound,
) -> vibe_rt::Result<Output> {
    let mut out = Output::open(resource, rate, channels, sound.0)?;
    if sound.1 != 0 {
        apply_sound(&mut out, sound);
    }
    Ok(out)
}

/// Whether a change of the sound settings needs another output: to or from Bluetooth or the
/// remote desktop (a different device, not just another destination of the firmware's).
fn needs_reopen(out: &Output, want: Sound) -> bool {
    (want.0 == Dest::Bluetooth) != out.is_bluetooth() || (want.0 == Dest::Remote) != out.is_remote()
}

/// Follows a change of the desktop's sound settings while playing.
fn apply_sound(out: &mut Output, sound: Sound) {
    if let Err(e) = out.set_volume(sound.1, sound.0) {
        vibe_rt::println!(
            "video: cannot set the sound to {:?}, {} cB: {:?}",
            sound.0,
            sound.1,
            e
        );
    }
}

fn le16(b: &[u8], at: usize) -> u32 {
    u16::from_le_bytes([b[at], b[at + 1]]) as u32
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Reads the chunks of a RIFF WAVE file: 16-bit PCM, 1 or 2 channels.
pub fn parse_wav(src: &mut dyn Source) -> Result<Wav, &'static str> {
    let mut head = [0u8; 12];
    src.read_at(0, &mut head).map_err(|_| "not a WAV file")?;
    if &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return Err("not a WAV file");
    }
    let mut at = 12u64;
    let mut fmt = None;
    while at + 8 <= src.len() {
        let mut ch = [0u8; 8];
        src.read_at(at, &mut ch).map_err(|_| "truncated WAV file")?;
        let size = le32(&ch, 4) as u64;
        let body = at + 8;
        match &ch[..4] {
            b"fmt " => {
                let mut f = [0u8; 16];
                if size < 16 {
                    return Err("bad WAV format chunk");
                }
                src.read_at(body, &mut f)
                    .map_err(|_| "truncated WAV file")?;
                let (tag, channels, rate, bits) =
                    (le16(&f, 0), le16(&f, 2), le32(&f, 4), le16(&f, 14));
                // PCM, or WAVE_FORMAT_EXTENSIBLE (whose sub-format we take to be PCM).
                if !(tag == 1 || tag == 0xfffe) || bits != 16 || !(1..=2).contains(&channels) {
                    return Err("only 16-bit PCM WAV, mono or stereo, is played");
                }
                fmt = Some((rate, channels));
            }
            b"data" => {
                let (rate, channels) = fmt.ok_or("WAV data before its format")?;
                let len = size.min(src.len().saturating_sub(body));
                return Ok(Wav {
                    rate,
                    channels,
                    data_offset: body,
                    data_len: len,
                });
            }
            _ => {}
        }
        at = body + size + (size & 1);
    }
    Err("no sound in this WAV file")
}

/// The thread body for a WAV file: plays it until told to quit.
pub fn run_wav(shared: Arc<Shared>, resource: Handle, path: String) {
    let (mut src, wav) = match open(&path) {
        Ok(x) => x,
        Err(e) => return shared.fail(e),
    };
    let frame_bytes = 2 * wav.channels as u64;
    let total = wav.data_len / frame_bytes;
    let duration_us = (total * 1_000_000 / wav.rate as u64) as i64;
    shared.state.lock().info = Some(Info {
        duration_us,
        video: false,
        frame_us: 0,
        description: alloc::format!(
            "{} Hz {}, WAV",
            wav.rate,
            if wav.channels == 2 { "stereo" } else { "mono" }
        ),
    });
    let mut sound = shared.state.lock().sound;
    let mut out = match open_output(&resource, wav.rate, wav.channels, sound) {
        Ok(o) => o,
        Err(e) => return shared.fail(alloc::format!("no sound output: {e:?}")),
    };
    vibe_rt::println!(
        "video: sound out: {} Hz, {} channels",
        wav.rate,
        wav.channels
    );
    // `base + played` is the frame being heard (`base` moves at a seek and a pause, when the
    // output drops what it held); `next` is the next frame to send.
    let mut base = 0i64;
    let mut next = 0u64;
    let mut paused = false;
    let mut bytes = Vec::new();
    let mut samples: Vec<i16> = Vec::new();
    let (mut underruns, mut stalls) = (0u32, 0u32);
    // The output went away (a Bluetooth device disconnected): another is opened.
    let mut lost = false;
    loop {
        let (quit, mut seek, want_pause, want_sound) = {
            let mut s = shared.state.lock();
            (s.quit, s.audio_seek.take(), s.paused, s.sound)
        };
        if quit {
            return;
        }
        if want_sound != sound || lost {
            let reopen = lost || needs_reopen(&out, want_sound);
            sound = want_sound;
            if !reopen {
                apply_sound(&mut out, sound);
            } else if let Ok(o) = open_output(&resource, wav.rate, wav.channels, sound) {
                // Another device: on from what was heard.
                let heard = (base + out.played_frames() as i64).max(0) as u64;
                let _ = out.stop();
                out = o;
                lost = false;
                seek = Some((heard * 1_000_000 / wav.rate as u64) as i64);
            }
        }
        if seek.is_none() && !paused && check_output(&mut out, &mut underruns, &mut stalls) {
            let heard = (base + out.played_frames() as i64).max(0) as u64;
            seek = Some((heard * 1_000_000 / wav.rate as u64) as i64);
        }
        if let Some(us) = seek {
            let _ = out.stop();
            let t = (us.max(0) as u64 * wav.rate as u64 / 1_000_000).min(total);
            base = t as i64 - out.played_frames() as i64;
            next = t;
            samples.clear();
            if !paused {
                let _ = out.start();
            }
        }
        if want_pause != paused {
            paused = want_pause;
            if paused {
                // Stop now; send again from what was heard.
                let _ = out.stop();
                next = (base + out.played_frames() as i64).max(0) as u64;
                samples.clear();
            } else {
                let _ = out.start();
            }
        }
        let heard = (base + out.played_frames() as i64).max(0) as u64;
        {
            let mut s = shared.state.lock();
            s.audio_clock = Some(((heard * 1_000_000 / wav.rate as u64) as i64, Instant::now()));
            s.ended = heard >= total;
        }
        if paused || next >= total && samples.is_empty() {
            let mut s = shared.state.lock();
            if s.seek.is_none() && !s.quit {
                s = shared
                    .cv
                    .wait_deadline(s, Some(Instant::now() + Duration::from_millis(50)))
                    .0;
            }
            drop(s);
            continue;
        }
        if samples.is_empty() {
            let frames = (total - next).min(2048);
            bytes.resize((frames * frame_bytes) as usize, 0);
            if src
                .read_at(wav.data_offset + next * frame_bytes, &mut bytes)
                .is_err()
            {
                return shared.fail(String::from("cannot read the sound"));
            }
            samples.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
            );
        }
        match out.write(&samples) {
            Ok(n) => {
                samples.drain(..n);
                next += n as u64 / wav.channels as u64;
            }
            Err(vibe_rt::Error::PEER_CLOSED) => {
                vibe_rt::println!("video: the sound device went (Bluetooth or remote desktop): sound elsewhere");
                lost = true;
                continue;
            }
            Err(e) => return shared.fail(alloc::format!("sound output failed: {e:?}")),
        }
        if !samples.is_empty() {
            let _ = out.wait(Instant::now() + Duration::from_millis(50));
        }
    }
}

fn open(path: &str) -> Result<(FileSource, Wav), String> {
    let f =
        vibe_rt::fs::File::open(path).map_err(|e| alloc::format!("cannot open {path}: {e:?}"))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut src = FileSource { f, len };
    let wav = parse_wav(&mut src).map_err(String::from)?;
    Ok((src, wav))
}

/// The thread body for a movie's sound (AAC): decodes it a few frames ahead of what is heard.
/// Without a sound track (or one this decoder does not take) it ends quietly: the pictures then
/// follow the wall clock.
pub fn run_movie(shared: Arc<Shared>, resource: Handle, path: String) {
    let Ok((mut src, movie)) = crate::player::open(&path) else {
        return;
    };
    let Some(track) = movie.audio() else {
        return;
    };
    let vibe_mp4::Codec::Aac(cfg) = &track.codec else {
        return;
    };
    let mut dec = vibe_aac::Decoder::new(cfg.core_sample_rate, cfg.channels);
    let (rate, channels) = (dec.sample_rate(), dec.channels() as u32);
    let mut sound = shared.state.lock().sound;
    let mut out = match open_output(&resource, rate, channels, sound) {
        Ok(o) => o,
        Err(e) => {
            vibe_rt::println!("video: no sound output ({:?}): pictures only", e);
            return;
        }
    };
    vibe_rt::println!(
        "video: sound: AAC (object type {}), {} Hz, {} channel(s){}",
        cfg.object_type,
        rate,
        cfg.channels,
        if cfg.object_type != cfg.core_object_type {
            " (HE-AAC: its AAC-LC core)"
        } else {
            ""
        }
    );
    let samples_of = |i: usize| track.samples.get(i).copied();
    // The segment being played: it starts at `seg_us` when the output had played `seg_played`
    // frames; `next` is the next sample to decode.
    let mut seg_us = 0i64;
    let mut seg_played = out.played_frames();
    let mut next = 0usize;
    let mut paused = false;
    let mut frame = Vec::new();
    let mut pcm: Vec<i16> = Vec::new();
    let mut errors = 0u32;
    let (mut underruns, mut stalls) = (0u32, 0u32);
    // The last position the output reported (see the clock below).
    let mut last_heard = i64::MIN;
    // The output went away (a Bluetooth device disconnected): another is opened.
    let mut lost = false;
    let restart = |at_us: i64, out: &mut Output, dec: &mut vibe_aac::Decoder| {
        let _ = out.stop();
        dec.reset();
        // One frame before the one holding `at_us`: the decoder's overlap needs it.
        let i = track
            .samples
            .iter()
            .rposition(|s| track.to_us(s.pts) <= at_us)
            .unwrap_or(0)
            .saturating_sub(1);
        (i, out.played_frames())
    };
    loop {
        let (quit, seek, want_pause, want_sound) = {
            let mut s = shared.state.lock();
            (s.quit, s.audio_seek.take(), s.paused, s.sound)
        };
        if quit {
            return;
        }
        let mut reopen = lost;
        if want_sound != sound {
            reopen |= needs_reopen(&out, want_sound);
            sound = want_sound;
            if !reopen {
                apply_sound(&mut out, sound);
            }
        }
        let heard_us =
            seg_us + ((out.played_frames() - seg_played) * 1_000_000 / rate as u64) as i64;
        // All the sound written: the output plays what it holds, then has nothing left (not a
        // stall to restart).
        let done = next >= track.samples.len() && pcm.is_empty();
        let mut jump = seek;
        if reopen && let Ok(o) = open_output(&resource, rate, channels, sound) {
            // Another device: on from what was heard.
            let _ = out.stop();
            out = o;
            lost = false;
            jump = Some(jump.unwrap_or(heard_us));
        }
        if jump.is_none()
            && !paused
            && !done
            && check_output(&mut out, &mut underruns, &mut stalls)
        {
            jump = Some(heard_us);
        }
        if want_pause != paused {
            paused = want_pause;
            if paused {
                // Stop now, ready to play from what was heard (`restart` leaves it stopped).
                jump = Some(jump.unwrap_or(heard_us));
            } else if jump.is_none() {
                // Positioned at the pause already: start the output again. (Without this the
                // firmware stays stopped and the clock, and the pictures with it, stand still.)
                seg_played = out.played_frames();
                let _ = out.start();
            }
        }
        if let Some(us) = jump {
            let (i, p) = restart(us, &mut out, &mut dec);
            next = i;
            seg_played = p;
            seg_us = samples_of(i).map_or(us, |s| track.to_us(s.pts));
            pcm.clear();
            if !paused {
                let _ = out.start();
            }
            shared.state.lock().audio_clock = Some((us, Instant::now()));
            last_heard = us;
            continue;
        }
        // The clock follows the output. Once the sound is over the output stops counting: the
        // clock then runs on by itself from the last sound heard, so pictures after it (a sound
        // track a little shorter than the pictures) still come due and the end is reached.
        if !paused && (!done || heard_us > last_heard) {
            shared.state.lock().audio_clock = Some((heard_us, Instant::now()));
            last_heard = heard_us;
        }
        if paused || done {
            let mut s = shared.state.lock();
            if s.audio_seek.is_none() && !s.quit && s.paused == paused {
                s = shared
                    .cv
                    .wait_deadline(s, Some(Instant::now() + Duration::from_millis(50)))
                    .0;
            }
            drop(s);
            continue;
        }
        if pcm.is_empty() {
            let s = track.samples[next];
            frame.resize(s.size as usize, 0);
            if src.read_at(s.offset, &mut frame).is_err() {
                return shared.fail(String::from("cannot read the sound"));
            }
            if let Err(e) = dec.decode(&frame, &mut pcm) {
                errors += 1;
                if errors <= 3 {
                    vibe_rt::println!("video: sound frame {} not decoded: {:?}", next, e);
                }
                // Silence in its place keeps the clock right.
                pcm.resize(vibe_aac::FRAME * channels as usize, 0);
            }
            next += 1;
        }
        match out.write(&pcm) {
            Ok(n) => {
                pcm.drain(..n);
            }
            Err(vibe_rt::Error::PEER_CLOSED) => {
                vibe_rt::println!("video: the sound device went (Bluetooth or remote desktop): sound elsewhere");
                lost = true;
                continue;
            }
            Err(e) => {
                vibe_rt::println!("video: sound output failed: {:?}", e);
                return;
            }
        }
        if !pcm.is_empty() {
            let _ = out.wait(Instant::now() + Duration::from_millis(50));
        }
    }
}
