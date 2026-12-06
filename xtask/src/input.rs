//! `cargo xtask input`: mouse and keyboard for a running vibeOS built with `--remote-input` (the
//! compositor's debug server, port 7070, `POST /input`; see `user/compositor/src/screencast.rs`).
//! With `cargo xtask capture --png` it lets a test (or an agent) drive and check the desktop
//! of a real board.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "\
usage: cargo xtask input --pi HOST[:PORT] [--gap MS] SCRIPT...

Sends mouse and keyboard input to a vibeOS built with --remote-input (e.g. cargo xtask
rpi3-jtag boot --release --system --remote-input). SCRIPT: commands separated by ';' or
newlines (several arguments are joined with ';'):
  move X Y            pointer to screen pixel (X, Y)
  click [BUTTON]      press and release: left (default), right, middle
  doubleclick         two left clicks
  down [BUTTON]       press; up [BUTTON]: release
  drag X1 Y1 X2 Y2    press at (X1, Y1), move to (X2, Y2) in steps, release
  scroll N            N wheel notches down (negative: up)
  type TEXT           types TEXT (the rest of the command; US keyboard layout)
  key KEYS            a key or a chord joined by '+': ctrl+alt+t, enter, esc, tab, f5,
                      shift+tab, super, up, pagedown, backspace, delete, space, a, 1...
  sleep MS            waits
--gap MS: pause after each command (default 60), so animations and repaints follow. The
whole script goes in one request and the board plays it with these waits (at most 4096
events and 120 s).
No authentication on the board's side: debug builds only.
";

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_WHEEL: u16 = 8;
const KEY_LEFTSHIFT: u16 = 42;

type Ev = (u16, u16, i32);

pub fn main(args: &[String]) -> Result<ExitCode, String> {
    let mut host = String::new();
    let mut gap = 60u64;
    let mut script = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pi" | "--host" => host = it.next().cloned().ok_or("--pi needs a value")?,
            "--gap" => {
                gap = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--gap needs milliseconds")?
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            _ => script.push(a.clone()),
        }
    }
    if host.is_empty() || script.is_empty() {
        return Err(format!("input: give --pi and a script\n{HELP}"));
    }
    let addr = if host.contains(':') {
        host
    } else {
        format!("{host}:7070")
    };
    let text = script.join(";");
    let cmds = parse(&text)?;
    // One request for the whole script, each event with the wait before it: the board plays
    // them with that timing, whatever the network does.
    let mut recs: Vec<(Ev, u32)> = Vec::new();
    let mut wait = 0u32;
    for c in cmds {
        match c {
            Cmd::Sleep(ms) => wait = wait.saturating_add(ms.min(u32::MAX as u64) as u32),
            Cmd::Events(batches) => {
                for (i, b) in batches.iter().enumerate() {
                    if i > 0 {
                        // Between the steps of one command (keys of a text, drag steps).
                        wait = wait.saturating_add(12);
                    }
                    for (k, &e) in b.iter().enumerate() {
                        recs.push((e, if k == 0 { wait } else { 0 }));
                    }
                    wait = 0;
                }
                wait = gap.min(u32::MAX as u64) as u32;
            }
        }
    }
    let total: u64 = recs.iter().map(|r| r.1 as u64).sum::<u64>() + wait as u64;
    send(&addr, &recs, total)?;
    if wait > 0 {
        std::thread::sleep(Duration::from_millis(wait as u64));
    }
    Ok(ExitCode::SUCCESS)
}

enum Cmd {
    /// Batches of events, each ending with a `SYN_REPORT`, sent one request each.
    Events(Vec<Vec<Ev>>),
    Sleep(u64),
}

fn syn(mut v: Vec<Ev>) -> Vec<Ev> {
    v.push((EV_SYN, 0, 0));
    v
}

fn parse(text: &str) -> Result<Vec<Cmd>, String> {
    let mut out = Vec::new();
    for raw in text.split([';', '\n']) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let rest = rest.trim();
        let nums = || -> Result<Vec<i32>, String> {
            rest.split_whitespace()
                .map(|n| {
                    n.parse()
                        .map_err(|_| format!("input: not a number in '{line}'"))
                })
                .collect()
        };
        let button = |s: &str| -> Result<u16, String> {
            match s {
                "" | "left" => Ok(0x110),
                "right" => Ok(0x111),
                "middle" => Ok(0x112),
                b => Err(format!("input: unknown button '{b}'")),
            }
        };
        let cmd = match word {
            "move" => match nums()?[..] {
                [x, y] => Cmd::Events(vec![syn(vec![(EV_ABS, 0, x), (EV_ABS, 1, y)])]),
                _ => return Err(format!("input: move X Y, not '{line}'")),
            },
            "click" => {
                let b = button(rest)?;
                Cmd::Events(vec![syn(vec![(EV_KEY, b, 1)]), syn(vec![(EV_KEY, b, 0)])])
            }
            "doubleclick" => Cmd::Events(
                (0..2)
                    .flat_map(|_| [syn(vec![(EV_KEY, 0x110, 1)]), syn(vec![(EV_KEY, 0x110, 0)])])
                    .collect(),
            ),
            "down" => Cmd::Events(vec![syn(vec![(EV_KEY, button(rest)?, 1)])]),
            "up" => Cmd::Events(vec![syn(vec![(EV_KEY, button(rest)?, 0)])]),
            "drag" => match nums()?[..] {
                [x1, y1, x2, y2] => {
                    let mut v = vec![
                        syn(vec![(EV_ABS, 0, x1), (EV_ABS, 1, y1)]),
                        syn(vec![(EV_KEY, 0x110, 1)]),
                    ];
                    let steps = 12;
                    for i in 1..=steps {
                        let x = x1 + (x2 - x1) * i / steps;
                        let y = y1 + (y2 - y1) * i / steps;
                        v.push(syn(vec![(EV_ABS, 0, x), (EV_ABS, 1, y)]));
                    }
                    v.push(syn(vec![(EV_KEY, 0x110, 0)]));
                    Cmd::Events(v)
                }
                _ => return Err(format!("input: drag X1 Y1 X2 Y2, not '{line}'")),
            },
            "scroll" => match nums()?[..] {
                // evdev: positive is away from the user (up).
                [n] => Cmd::Events(vec![syn(vec![(EV_REL, REL_WHEEL, -n)])]),
                _ => return Err(format!("input: scroll N, not '{line}'")),
            },
            "type" => {
                let text = rest.trim_matches('"');
                let mut v = Vec::new();
                for c in text.chars() {
                    let (shift, code) =
                        char_key(c).ok_or_else(|| format!("input: cannot type '{c}'"))?;
                    v.extend(tap(&[(shift, code)]));
                }
                Cmd::Events(v)
            }
            "key" => {
                let mut keys = Vec::new();
                for k in rest.split('+').map(str::trim).filter(|k| !k.is_empty()) {
                    keys.push(
                        named_key(k)
                            .map(|c| (false, c))
                            .or_else(|| {
                                let mut ch = k.chars();
                                match (ch.next(), ch.next()) {
                                    (Some(c), None) => char_key(c),
                                    _ => None,
                                }
                            })
                            .ok_or_else(|| format!("input: unknown key '{k}'"))?,
                    );
                }
                if keys.is_empty() {
                    return Err(format!("input: key KEYS, not '{line}'"));
                }
                Cmd::Events(tap(&keys))
            }
            "sleep" | "wait" => match nums()?[..] {
                [ms] if ms >= 0 => Cmd::Sleep(ms as u64),
                _ => return Err(format!("input: sleep MS, not '{line}'")),
            },
            w => return Err(format!("input: unknown command '{w}'\n{HELP}")),
        };
        out.push(cmd);
    }
    Ok(out)
}

/// Presses `keys` in order (each with shift first if it needs it), then releases them in
/// reverse: one batch per event, so the desktop sees a real chord.
fn tap(keys: &[(bool, u16)]) -> Vec<Vec<Ev>> {
    let mut v = Vec::new();
    let shift = keys.iter().any(|k| k.0);
    if shift {
        v.push(syn(vec![(EV_KEY, KEY_LEFTSHIFT, 1)]));
    }
    for &(_, c) in keys {
        v.push(syn(vec![(EV_KEY, c, 1)]));
    }
    for &(_, c) in keys.iter().rev() {
        v.push(syn(vec![(EV_KEY, c, 0)]));
    }
    if shift {
        v.push(syn(vec![(EV_KEY, KEY_LEFTSHIFT, 0)]));
    }
    v
}

/// Linux key codes by name.
fn named_key(k: &str) -> Option<u16> {
    Some(match k.to_ascii_lowercase().as_str() {
        "esc" | "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "enter" | "return" => 28,
        "ctrl" | "control" => 29,
        "shift" => 42,
        "alt" => 56,
        "space" => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "rightctrl" => 97,
        "altgr" | "rightalt" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "super" | "meta" | "win" => 125,
        _ => return None,
    })
}

/// The key (and whether shift is needed) typing `c` on a US layout.
fn char_key(c: char) -> Option<(bool, u16)> {
    const ROW_Q: &str = "qwertyuiop";
    const ROW_A: &str = "asdfghjkl";
    const ROW_Z: &str = "zxcvbnm";
    let lower = c.to_ascii_lowercase();
    let shift_letter = c.is_ascii_uppercase();
    if let Some(i) = ROW_Q.find(lower) {
        return Some((shift_letter, 16 + i as u16));
    }
    if let Some(i) = ROW_A.find(lower) {
        return Some((shift_letter, 30 + i as u16));
    }
    if let Some(i) = ROW_Z.find(lower) {
        return Some((shift_letter, 44 + i as u16));
    }
    let plain = |code| Some((false, code));
    let shifted = |code| Some((true, code));
    match c {
        '1'..='9' => plain(2 + (c as u16 - '1' as u16)),
        '0' => plain(11),
        '!' => shifted(2),
        '@' => shifted(3),
        '#' => shifted(4),
        '$' => shifted(5),
        '%' => shifted(6),
        '^' => shifted(7),
        '&' => shifted(8),
        '*' => shifted(9),
        '(' => shifted(10),
        ')' => shifted(11),
        '-' => plain(12),
        '_' => shifted(12),
        '=' => plain(13),
        '+' => shifted(13),
        '[' => plain(26),
        '{' => shifted(26),
        ']' => plain(27),
        '}' => shifted(27),
        ';' => plain(39),
        ':' => shifted(39),
        '\'' => plain(40),
        '"' => shifted(40),
        '`' => plain(41),
        '~' => shifted(41),
        '\\' => plain(43),
        '|' => shifted(43),
        ',' => plain(51),
        '<' => shifted(51),
        '.' => plain(52),
        '>' => shifted(52),
        '/' => plain(53),
        '?' => shifted(53),
        ' ' => plain(57),
        '\n' => plain(28),
        '\t' => plain(15),
        _ => None,
    }
}

fn send(addr: &str, recs: &[(Ev, u32)], total_ms: u64) -> Result<(), String> {
    if recs.len() > 4096 || total_ms > 120_000 {
        return Err("input: a script is at most 4096 events and 120 s of waits".into());
    }
    let mut body = Vec::with_capacity(recs.len() * 12);
    for &((t, c, v), wait) in recs {
        body.extend_from_slice(&t.to_le_bytes());
        body.extend_from_slice(&c.to_le_bytes());
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&wait.to_le_bytes());
    }
    let mut s = TcpStream::connect(addr).map_err(|e| {
        format!("input: cannot connect to {addr}: {e} (was the image built with --remote-input?)")
    })?;
    s.set_read_timeout(Some(Duration::from_millis(total_ms + 10_000)))
        .ok();
    let head = format!(
        "POST /input HTTP/1.0\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())
        .and_then(|_| s.write_all(&body))
        .map_err(|e| format!("input: {e}"))?;
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    if !reply.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "input: the board refused: {} (built without --remote-input?)",
            reply.lines().next().unwrap_or("no answer")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts() {
        let c = parse("move 10 20; click; type Hi!; key ctrl+alt+t; sleep 5").unwrap();
        assert_eq!(c.len(), 5);
        let Cmd::Events(m) = &c[0] else { panic!() };
        assert_eq!(m[0], [(EV_ABS, 0, 10), (EV_ABS, 1, 20), (EV_SYN, 0, 0)]);
        // "Hi!": shift+h, i, shift+1, each pressed and released.
        let Cmd::Events(t) = &c[2] else { panic!() };
        assert_eq!(t.len(), 4 + 2 + 4);
        assert_eq!(t[1][0], (EV_KEY, 35, 1));
        // A chord: all pressed, then released in reverse.
        let Cmd::Events(k) = &c[3] else { panic!() };
        let order: Vec<(u16, i32)> = k.iter().map(|b| (b[0].1, b[0].2)).collect();
        assert_eq!(
            order,
            [(29, 1), (56, 1), (20, 1), (20, 0), (56, 0), (29, 0)]
        );
        assert!(matches!(c[4], Cmd::Sleep(5)));
        assert!(parse("move 1").is_err());
        assert!(parse("type é").is_err());
        assert!(parse("key hyper").is_err());
    }
}
