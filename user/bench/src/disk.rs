//! The filesystem under `--dir`: sequential and random I/O, small files, sync latency. Works in
//! a directory of its own, removed at the end (also after Ctrl-C or an error).

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::fs::{self, File};
use vibe_rt::time::{Duration, Instant};

use crate::{Opts, Report, Rng};

const CHUNK: usize = 1 << 20;

pub fn run(r: &mut Report, o: &Opts) -> Result<(), String> {
    // Nowhere to write (no data disk: `/data` is the read-only system image) is not a
    // failure of the machine: say so and go on.
    let stats = fs::create_dir_all(&o.dir).and_then(|_| fs::statfs(&o.dir));
    let avail = match stats {
        Ok(s) if !s.read_only() => s.avail_bytes(),
        Ok(_) | Err(vibe_rt::Error::READ_ONLY) => {
            r.note(
                "disk",
                &format!("skipped: {} is read-only (no data disk?)", o.dir),
            );
            return Ok(());
        }
        Err(e) => return Err(format!("{}: {e:?}", o.dir)),
    };
    // Copy-on-write: leave room for the metadata and the old blocks a commit still holds.
    let size = (o.size as u64).min(avail / 3) as usize & !(CHUNK - 1);
    if size < CHUNK {
        r.note(
            "disk",
            &format!("skipped: {} MiB free in {}", avail >> 20, o.dir),
        );
        return Ok(());
    }
    let work = format!(
        "{}/bench.{}",
        o.dir.trim_end_matches('/'),
        Instant::now().as_nanos() % 1_000_000_007
    );
    fs::create_dir(&work).map_err(|e| format!("{work}: {e:?}"))?;
    let res = measure(r, o, &work, size);
    let cleanup = fs::remove_dir_all(&work).and_then(|_| fs::sync());
    res?;
    cleanup.map_err(|e| format!("removing {work}: {e:?}"))
}

fn measure(r: &mut Report, o: &Opts, work: &str, size: usize) -> Result<(), String> {
    let e = |what: &str| {
        let what = String::from(what);
        move |err: vibe_rt::Error| format!("{what}: {err:?}")
    };
    r.note(
        "disk",
        &format!("{work}: {} MiB file, 1 MiB per call", size >> 20),
    );
    fs::sync().map_err(e("sync"))?;
    let mut buf = vec![0u8; CHUNK];
    let mut g = Rng::new(3);
    for b in buf.as_chunks_mut::<8>().0 {
        *b = g.next_u64().to_le_bytes(); // incompressible, never all zero
    }

    let path = format!("{work}/seq");
    let f = File::create(&path).map_err(e("create"))?;
    let t = Instant::now();
    for _ in 0..size / CHUNK {
        f.write_all(&buf).map_err(e("write"))?;
        // Ctrl-C within a chunk, not after the whole file (the caller removes it).
        if r.stop() {
            return Ok(());
        }
    }
    let buffered = t.elapsed();
    f.sync_all().map_err(e("sync"))?;
    let w = t.elapsed();
    drop(f);
    r.add("disk", "sequential write + sync", mb(size, w), "MB/s");
    r.add(
        "disk",
        "sequential write, before the sync",
        mb(size, buffered),
        "MB/s",
    );
    if r.stop() {
        return Ok(());
    }

    let f = File::open(&path).map_err(e("open"))?;
    let t = Instant::now();
    let mut total = 0;
    loop {
        let n = f.read(&mut buf).map_err(e("read"))?;
        if n == 0 {
            break;
        }
        total += n;
        if r.stop() {
            return Ok(());
        }
    }
    let rd = t.elapsed();
    if total != size {
        return Err(format!("read {total} of {size} bytes back"));
    }
    r.add("disk", "sequential read", mb(size, rd), "MB/s");

    // Random 4 KiB reads over the whole file (mostly outside the 8 MiB block cache).
    let reads = if o.quick { 200 } else { 4000 };
    let blocks = size / 4096;
    let mut small = [0u8; 4096];
    let t = Instant::now();
    for i in 0..reads {
        let off = g.below(blocks) as u64 * 4096;
        f.read_at(&mut small, off).map_err(e("read_at"))?;
        if i % 64 == 63 && r.stop() {
            return Ok(());
        }
    }
    let el = t.elapsed();
    drop(f);
    r.add(
        "disk",
        "random 4 KiB reads",
        reads as f64 / el.as_secs_f64().max(1e-9),
        "IOPS",
    );
    fs::remove_file(&path).map_err(e("remove"))?;
    fs::sync().map_err(e("sync"))?;
    if r.stop() {
        return Ok(());
    }

    // Small files: create + write 1 KiB + close, then one sync for all; then delete them.
    let files = if o.quick { 50 } else { 1000 };
    let t = Instant::now();
    for i in 0..files {
        let f = File::create_new(&format!("{work}/s{i}")).map_err(e("create"))?;
        f.write_all(&buf[..1024]).map_err(e("write"))?;
        if i % 100 == 99 && r.stop() {
            return Ok(());
        }
    }
    let created = t.elapsed();
    fs::sync().map_err(e("sync"))?;
    r.add(
        "disk",
        &format!("create {files} files of 1 KiB"),
        files as f64 / created.as_secs_f64().max(1e-9),
        "files/s",
    );
    r.add(
        "disk",
        "  ... and the sync that commits them",
        (t.elapsed() - created).as_secs_f64() * 1000.0,
        "ms",
    );

    // Sync latency after a one-byte change (median).
    let mut lat: Vec<Duration> = Vec::new();
    for i in 0..if o.quick { 3 } else { 15 } {
        fs::write(&format!("{work}/s{i}"), b"x").map_err(e("write"))?;
        let t = Instant::now();
        fs::sync().map_err(e("sync"))?;
        lat.push(t.elapsed());
    }
    lat.sort();
    r.add(
        "disk",
        "sync after a small change (median)",
        lat[lat.len() / 2].as_secs_f64() * 1000.0,
        "ms",
    );

    let t = Instant::now();
    for i in 0..files {
        fs::remove_file(&format!("{work}/s{i}")).map_err(e("remove"))?;
    }
    fs::sync().map_err(e("sync"))?;
    r.add(
        "disk",
        &format!("delete {files} files + sync"),
        files as f64 / t.elapsed().as_secs_f64().max(1e-9),
        "files/s",
    );
    Ok(())
}

fn mb(bytes: usize, t: Duration) -> f64 {
    bytes as f64 / t.as_secs_f64().max(1e-9) / 1e6
}
