//! mic: a Bluetooth headset's microphone (`vibe_rt::btmic`). Needs the `media` capability: the
//! launcher's "Microphone" entry runs `mic test --wait` in a terminal.
//!
//! ```text
//! mic test [SECONDS] [--wait]   records (5 s) with a level meter, keeps it as /data/mic.wav
//!                               and plays it on the headset (`--wait`: until Enter)
//! mic record FILE.wav [SECONDS] records to a WAV file (10 s)
//! ```

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::abi::obj;
use vibe_rt::audio::{Dest, Output};
use vibe_rt::btmic::{Mic, State};
use vibe_rt::cli::Io;
use vibe_rt::error::Error;
use vibe_rt::fs::File;
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{Handle, process, start};

vibe_rt::entry!(main);

const USAGE: &str = "usage: mic test [SECONDS] [--wait] | mic record FILE.wav [SECONDS]\n";
/// How long to wait for a headset and its microphone.
const PATIENCE: Duration = Duration::from_secs(30);
const MAX_SECONDS: u32 = 600;

/// A line to the terminal, at once.
macro_rules! say {
    ($io:expr, $($a:tt)*) => {{
        let _ = writeln!($io.out, $($a)*);
        $io.out.flush();
    }};
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut args: Vec<&str> = process::args().skip(1).collect();
    let wait = args.last() == Some(&"--wait");
    if wait {
        args.pop();
    }
    let seconds = |s: Option<&&str>, d: u32| match s {
        None => Some(d),
        Some(s) => s.parse().ok().filter(|n| (1..=MAX_SECONDS).contains(n)),
    };
    let (path, secs, play) = match args.as_slice() {
        [] => ("/data/mic.wav", Some(5), true),
        ["test", rest @ ..] if rest.len() < 2 => ("/data/mic.wav", seconds(rest.first(), 5), true),
        ["record", path, rest @ ..] if rest.len() < 2 => (*path, seconds(rest.first(), 10), false),
        _ => ("", None, false),
    };
    let Some(secs) = secs else {
        let _ = io.err().write_str(USAGE);
        return 2;
    };
    let Some(res) = start::take_startup_handle_of_type(obj::RESOURCE) else {
        let _ = writeln!(
            io.err(),
            "mic: needs the media capability (the launcher's \"Microphone\" entry)"
        );
        return 2;
    };
    let status = run(&mut io, &res, path, secs, play);
    if wait {
        say!(io, "\nPress Enter to close.");
        if let Some(input) = io.input.as_mut() {
            let mut b = [0u8; 1];
            let _ = vibe_rt::io::Read::read(input, &mut b);
        }
    }
    status
}

fn run(io: &mut Io, res: &Handle, path: &str, secs: u32, play: bool) -> i32 {
    let mut pcm = Vec::new();
    let rate = match record(io, res, secs, &mut pcm) {
        Ok(r) => r,
        Err(why) => {
            say!(io, "mic: {why}");
            return 1;
        }
    };
    match File::create(path).and_then(|f| f.write_all(&wav(&pcm, rate))) {
        Ok(()) => say!(io, "Kept as {path}."),
        Err(e) => {
            say!(io, "mic: {path}: {e:?}");
            return 1;
        }
    }
    if play {
        say!(io, "Playing it back...");
        if let Err(e) = playback(res, &pcm, rate) {
            say!(io, "mic: playing: {e:?}");
            return 1;
        }
    }
    0
}

/// Records `secs` seconds of speech: the rate.
fn record(io: &mut Io, res: &Handle, secs: u32, pcm: &mut Vec<i16>) -> Result<u32, &'static str> {
    let mut mic = Mic::open(res).map_err(|e| match e {
        Error::BUSY => "another program is using the microphone",
        Error::NET_DOWN => "Bluetooth is off (boot option bt=on)",
        _ => "the microphone could not be opened",
    })?;
    let asked = Instant::now();
    let mut told = None;
    let rate = loop {
        let s = mic.state().map_err(|_| "the microphone went away")?;
        if told != Some(s) {
            told = Some(s);
            match s {
                State::NoHeadset => say!(io, "Switch on a paired headset that has a microphone..."),
                State::Opening => say!(io, "Turning the headset's microphone on..."),
                State::On(rate) => break rate,
                State::Failed => {
                    return Err("the headset did not turn its microphone on (see dmesg)");
                }
            }
        }
        if mic.wait(asked + PATIENCE).is_err() {
            return Err("no headset microphone within 30 seconds");
        }
    };
    say!(
        io,
        "On, {rate} samples a second. Speak now, for {secs} seconds:"
    );
    let want = (secs * rate) as usize;
    let (mut shown, mut peak_all) = (0, 0u16);
    while pcm.len() < want {
        mic.read(pcm).map_err(|_| "reading failed")?;
        // Ten bars a second, over each one's own samples.
        while pcm.len() - shown >= rate as usize / 10 {
            let part = &pcm[shown..shown + rate as usize / 10];
            shown += part.len();
            let peak = part.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            peak_all = peak_all.max(peak);
            // 3 dB a step, from -60 dB.
            let (mut bars, mut level) = (0, 33u32);
            while bars < 20 && peak as u32 > level {
                bars += 1;
                level = level * 181 / 128;
            }
            let _ = write!(io.out, "\r[{:<20}]", &"####################"[..bars]);
            io.out.flush();
        }
        let _ = mic.wait(Instant::now() + Duration::from_millis(500));
        if !matches!(mic.state(), Ok(State::On(_))) && pcm.len() < want {
            say!(io, "");
            return Err("the headset turned its microphone off");
        }
    }
    pcm.truncate(want);
    let i = *mic.info();
    say!(
        io,
        "\nLoudest sample {peak_all} of 32768; {} packets, {} damaged, {} frames lost, {} bytes late.",
        i.packets,
        i.bad,
        mic.lost(),
        i.dropped
    );
    Ok(rate)
}

fn playback(res: &Handle, pcm: &[i16], rate: u32) -> vibe_rt::error::Result<()> {
    // The headset goes back from its microphone to music first; without one, wherever sound goes.
    let mut o = Output::open(res, rate, 1, Dest::Bluetooth)?;
    let mut left = pcm;
    let end = Instant::now() + Duration::from_secs(pcm.len() as u64 / rate as u64 + 15);
    while !left.is_empty() && Instant::now() < end {
        let n = o.write(left)?;
        left = &left[n..];
        if n == 0 {
            match o.wait(Instant::now() + Duration::from_millis(200)) {
                Ok(()) | Err(Error::TIMED_OUT) => {}
                Err(e) => return Err(e),
            }
        }
    }
    while o.latency_frames() > 0 && Instant::now() < end {
        vibe_rt::thread::sleep(Duration::from_millis(50));
    }
    // What the headset itself still holds.
    vibe_rt::thread::sleep(Duration::from_millis(300));
    Ok(())
}

/// A WAV file of 16-bit mono samples.
fn wav(pcm: &[i16], rate: u32) -> Vec<u8> {
    let bytes = pcm.len() as u32 * 2;
    let mut f = Vec::with_capacity(44 + bytes as usize);
    f.extend_from_slice(b"RIFF");
    f.extend_from_slice(&(36 + bytes).to_le_bytes());
    f.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    f.extend_from_slice(&rate.to_le_bytes());
    f.extend_from_slice(&(rate * 2).to_le_bytes());
    f.extend_from_slice(b"\x02\0\x10\0data");
    f.extend_from_slice(&bytes.to_le_bytes());
    f.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    f
}
