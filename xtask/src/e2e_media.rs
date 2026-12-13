//! `cargo xtask e2e`, media phase: a USB stick with a FAT32 volume (built here with
//! [`crate::fat`]) on QEMU's xHCI, as a person would use one:
//!
//! * plugged in at boot, it is mounted at `/media/E2ESTICK` and its files read back;
//! * the shell writes a file there; the file manager opens the volume and shows its Eject
//!   button; ejecting is refused while a file on it is open, then done with the button, and
//!   the app leaves the volume; the file written is on the image afterwards (read on the host);
//! * formatted as exFAT from the shell (`format`): mounted again as `/media/Fresh Disk`,
//!   empty, written; the stick checked on the host afterwards (vibe-fat, `fsck.exfat`);
//! * pulled out (QMP `device_del`) and plugged in again (`blockdev-add` + `device_add`), it is
//!   mounted again, and pulled out without ejecting it is unmounted;
//! * the serial log holds no panic.
//!
//! Screenshots: `target/e2e/media-*.png`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::e2e::{Report, shot};
use crate::screenshot::Session;

const STICK_MIB: u64 = 40;
const HELLO: &[u8] = b"hello from a FAT32 stick\n";

fn stick_path(out: &Path) -> PathBuf {
    out.join("media-stick.img")
}

/// The stick: a FAT32 volume on the whole disk (no partition table), labelled `E2ESTICK`.
pub fn prepare_stick(out: &Path) -> Result<String, String> {
    let mut b = crate::fat::Builder::new(STICK_MIB << 20, 0, "E2ESTICK");
    b.add("hello.txt", HELLO.to_vec())?;
    b.add("Holiday Photos/read me first.txt", b"long names\n".to_vec())?;
    let (img, _) = b.build()?;
    let p = stick_path(out);
    std::fs::write(&p, img).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p.display().to_string())
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// `... content X,Y WxH ...` of a compositor window line.
fn content(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.split(" content ").nth(1)?;
    let mut f = rest.split_whitespace();
    let (x, y) = f.next()?.split_once(',')?;
    let (w, h) = f.next()?.split_once('x')?;
    Some((
        x.parse().ok()?,
        y.parse().ok()?,
        w.parse().ok()?,
        h.parse().ok()?,
    ))
}

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let t = Duration::from_secs(15);
    // Mounted while the desktop starts: maybe already logged.
    let m = match s
        .serial_lines()
        .into_iter()
        .find(|l| l.contains("media: FAT32 sda"))
    {
        Some(l) => l,
        None => s.wait_serial("media: FAT32 sda", t)?,
    };
    r.check(m.ends_with("at /media/E2ESTICK"), || {
        format!("mount line: {m}")
    });
    sleep(1000);
    s.serial_line("cat /media/E2ESTICK/hello.txt")?;
    s.wait_serial("hello from a FAT32 stick", t)?;
    s.serial_line("cat '/media/E2ESTICK/holiday photos/READ ME FIRST.TXT'")?;
    s.wait_serial("long names", t)?;
    // A folder's size is its number of entries (the file manager shows "1 item").
    s.serial_line("ls -l /media/E2ESTICK")?;
    let l = s.wait_serial("Holiday Photos/", t)?;
    r.check(l.contains(" 1 ent"), || format!("folder entry count: {l}"));
    s.serial_line("echo written-by-the-guest > /media/E2ESTICK/guest.txt; echo wrote=$?")?;
    s.wait_serial("wrote=0", t)?;

    // The file manager on the stick: its Eject button.
    s.serial_line("run /bin/files /media/E2ESTICK &")?;
    s.wait_serial("files: listed /media/E2ESTICK (", t)?;
    let w = s.wait_serial("\"Files \u{2014} E2ESTICK\"", t)?;
    let (cx, cy, cw, ch) = content(&w).ok_or_else(|| format!("no geometry in {w:?}"))?;
    sleep(500);
    shot(s, "media-1-stick", out)?;
    // A file held open: eject is refused.
    s.serial_line("sleep 4 < /media/E2ESTICK/hello.txt &")?;
    sleep(500);
    let (ex, ey) = (cx + cw - 40, cy + ch - 15);
    s.move_to(ex, ey)?;
    sleep(100);
    s.button("left", true)?;
    s.button("left", false)?;
    s.wait_serial(
        "files: error: A file on \u{201c}E2ESTICK\u{201d} is still open",
        t,
    )?;
    sleep(4500);
    s.button("left", true)?;
    s.button("left", false)?;
    s.wait_serial("media: /media/E2ESTICK ejected", t)?;
    s.wait_serial(
        "files: note: \u{201c}E2ESTICK\u{201d} can be removed safely.",
        t,
    )?;
    sleep(400);
    shot(s, "media-2-ejected", out)?;
    // Ejected: what the guest wrote is on the stick (read on the host; QEMU writes through).
    check_fat32(out, &mut r)?;

    // Pulled out, plugged in again: mounted again; pulled out without eject: unmounted.
    s.qmp("device_del", Some(r#"{"id":"stick0"}"#))?;
    s.wait_serial("usb: sda removed", t)?;
    // The image again, as a new drive: QEMU deletes the old `-drive` with its device, a
    // moment after the guest saw the device leave (until then the image is locked).
    let file = crate::qmp::quote(&stick_path(out).display().to_string());
    let node = format!(
        r#"{{"driver":"raw","node-name":"stick2","file":{{"driver":"file","filename":{file}}}}}"#
    );
    s.qmp("blockdev-add", Some(&node))?;
    let add =
        r#"{"driver":"usb-storage","bus":"xhci.0","port":"2","drive":"stick2","id":"stick1"}"#;
    let mut tries = 0;
    while let Err(e) = s.qmp("device_add", Some(add)) {
        tries += 1;
        if tries == 40 {
            return Err(e);
        }
        sleep(250);
    }
    let m = s.wait_serial("media: FAT32 sd", t)?;
    r.check(m.ends_with("at /media/E2ESTICK"), || {
        format!("remount: {m}")
    });
    s.serial_line("ls /media/E2ESTICK")?;
    s.wait_serial("guest.txt", t)?;
    // Formatted as exFAT from the shell: mounted again under the new name, empty; written.
    s.serial_line("format /media/E2ESTICK exfat Fresh Disk")?;
    let f = s.wait_serial("formatted as exFAT", Duration::from_secs(30))?;
    r.check(f.contains("\"Fresh Disk\""), || format!("format line: {f}"));
    let m = s.wait_serial("media: exFAT sd", t)?;
    r.check(m.ends_with("at /media/Fresh Disk"), || {
        format!("after format: {m}")
    });
    // (`ent""ries` so that the echoed command line does not match.)
    s.serial_line("n=$(ls '/media/Fresh Disk' | wc -l); echo ent\"\"ries=$n")?;
    let n = s.wait_serial("entries=", t)?;
    r.check(
        n.split("entries=").nth(1).map(str::trim) == Some("0"),
        || format!("after format: {n}"),
    );
    s.serial_line(
        "echo after-format > '/media/Fresh Disk/after format.txt'; sync; echo synced=$?",
    )?;
    s.wait_serial("synced=0", t)?;
    s.qmp("device_del", Some(r#"{"id":"stick1"}"#))?;
    s.wait_serial("removed without eject", t)?;
    s.serial_line("ls /media; echo listed=done")?;
    s.wait_serial("listed=done", t)?;
    Ok(r)
}

/// After the eject: what the guest wrote is on the stick's FAT32 volume.
fn check_fat32(out: &Path, r: &mut Report) -> Result<(), String> {
    let p = stick_path(out);
    let img = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let fat = crate::fat::Reader::new(&img)?;
    let got = fat.read("/guest.txt");
    r.check(
        got.as_deref() == Ok(b"written-by-the-guest\n".as_slice()),
        || format!("guest.txt on the stick: {got:?}"),
    );
    let hello = fat.read("/hello.txt");
    r.check(hello.as_deref() == Ok(HELLO), || {
        format!("hello.txt: {hello:?}")
    });
    Ok(())
}

/// The stick image, read-only, for vibe-fat.
struct Mem(Vec<u8>);

impl vibe_fat::Disk for Mem {
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), vibe_fat::Error> {
        let at = sector as usize * vibe_fat::SECTOR;
        let src = self.0.get(at..at + buf.len()).ok_or(vibe_fat::Error::Io)?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), vibe_fat::Error> {
        Err(vibe_fat::Error::Io)
    }
    fn sectors(&self) -> u64 {
        (self.0.len() / vibe_fat::SECTOR) as u64
    }
}

/// After the run: the stick holds the exFAT volume the guest made, with the file written
/// after the format; `fsck.exfat` (when the host has it) finds it clean.
pub fn check_stick(out: &Path, r: &mut Report) -> Result<(), String> {
    let p = stick_path(out);
    let img = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut v = match vibe_fat::Volume::open(Mem(img)) {
        Ok(v) => v,
        Err((e, _)) => {
            r.check(false, || {
                format!("the formatted stick does not open: {e:?}")
            });
            return Ok(());
        }
    };
    r.check(
        v.kind() == "exFAT" && v.label() == Some("Fresh Disk"),
        || format!("formatted stick: {} {:?}", v.kind(), v.label()),
    );
    let root = v.root();
    let got = v.lookup(root, "after format.txt").and_then(|e| {
        let mut b = vec![0u8; e.size as usize];
        v.read(&e, 0, &mut b).map(|_| b)
    });
    r.check(got.as_deref() == Ok(b"after-format\n".as_slice()), || {
        format!("after format.txt: {got:?}")
    });
    if let Some(fsck) = ["/usr/sbin/fsck.exfat", "/sbin/fsck.exfat"]
        .iter()
        .map(Path::new)
        .find(|p| p.exists())
    {
        let o = std::process::Command::new(fsck)
            .arg("-n")
            .arg(&p)
            .output()
            .map_err(|e| e.to_string())?;
        r.check(o.status.success(), || {
            format!("fsck.exfat: {}", String::from_utf8_lossy(&o.stdout))
        });
    }
    Ok(())
}
