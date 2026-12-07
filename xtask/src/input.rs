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
  glide X Y [MS]      pointer to (X, Y) smoothly from where the last move left it, in MS
                      (default 500; eased; a jump if no move came before)
  click [BUTTON]      press and release: left (default), right, middle
  doubleclick         two left clicks
  down [BUTTON]       press; up [BUTTON]: release
  drag X1 Y1 X2 Y2    press at (X1, Y1), move to (X2, Y2) in steps, release
  scroll N            N wheel notches down (negative: up)
  type TEXT           types TEXT (the rest of the command; US keyboard layout)
  key KEYS            a key or a chord joined by '+': ctrl+alt+t, enter, esc, tab, f5,
                      shift+tab, super, up, pagedown, backspace, delete, space, a, 1...
  pace MS             later `type` commands wait MS between keys (default 12; demos: 60..90,
                      varied a little so it reads as typing)
  sleep MS            waits
--gap MS: pause after each command (default 60), so animations and repaints follow. The
board plays a request with these waits (at most 4096 events and 120 s); a longer script is
sent as several requests, one after the other.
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
    let mut p = Player::new(&host, gap);
    p.run(&script.join(";"))?;
    Ok(ExitCode::SUCCESS)
}

/// Plays input scripts on a board, remembering where the pointer is between them (for
/// `glide`) and the typing pace.
pub struct Player {
    addr: String,
    gap: u32,
    st: State,
}

/// What a script changes for the commands after it.
struct State {
    /// The pointer, as the last move left it.
    pos: Option<(i32, i32)>,
    /// Milliseconds between typed keys.
    pace: u32,
    /// For the pace's variation.
    seed: u32,
}

/// Records one request may carry, and its waits: the board's limits, with room to spare.
const REQ_EVENTS: usize = 4000;
const REQ_WAIT_MS: u64 = 100_000;

impl Player {
    pub fn new(host: &str, gap: u64) -> Player {
        Player {
            addr: if host.contains(':') {
                host.to_string()
            } else {
                format!("{host}:7070")
            },
            gap: gap.min(u32::MAX as u64) as u32,
            st: State {
                pos: None,
                pace: 12,
                seed: 0x9e37_79b9,
            },
        }
    }

    /// Plays `text` (commands separated by ';' or newlines) and returns once the board has.
    pub fn run(&mut self, text: &str) -> Result<(), String> {
        self.play(text, &[';', '\n'])
    }

    /// Like [`Player::run`] with one command per line: `;` stays in `type` text (scene files).
    pub fn run_lines(&mut self, text: &str) -> Result<(), String> {
        self.play(text, &['\n'])
    }

    fn play(&mut self, text: &str, seps: &[char]) -> Result<(), String> {
        let cmds = parse_split(text, seps, &mut self.st)?;
        // Each event with the wait before it: the board plays them with that timing,
        // whatever the network does.
        let mut recs: Vec<(Ev, u32)> = Vec::new();
        let mut wait = 0u32;
        for c in cmds {
            match c {
                Cmd::Sleep(ms) => wait = wait.saturating_add(ms.min(u32::MAX as u64) as u32),
                Cmd::Events(batches) => {
                    for (i, (b, before)) in batches.iter().enumerate() {
                        if i > 0 {
                            wait = wait.saturating_add(*before);
                        }
                        for (k, &e) in b.iter().enumerate() {
                            recs.push((e, if k == 0 { wait } else { 0 }));
                        }
                        wait = 0;
                    }
                    wait = self.gap;
                }
            }
        }
        // In requests within the board's limits, cut between batches (after a SYN_REPORT).
        let mut start = 0;
        while start < recs.len() {
            let (mut end, mut ms, mut cut) = (start, 0u64, start);
            while end < recs.len() && end - start < REQ_EVENTS && ms + (recs[end].1 as u64) < REQ_WAIT_MS {
                ms += recs[end].1 as u64;
                end += 1;
                if recs[end - 1].0.0 == EV_SYN {
                    cut = end;
                }
            }
            if end == recs.len() {
                cut = end;
            }
            if cut == start {
                return Err("input: one command waits too long (over 100 s)".into());
            }
            let chunk = &recs[start..cut];
            send(&self.addr, chunk, chunk.iter().map(|r| r.1 as u64).sum())?;
            start = cut;
        }
        if wait > 0 {
            std::thread::sleep(Duration::from_millis(wait as u64));
        }
        Ok(())
    }
}

enum Cmd {
    /// Batches of events, each ending with a `SYN_REPORT`, with the milliseconds to wait
    /// before each (the first one's is the gap after the previous command instead).
    Events(Vec<(Vec<Ev>, u32)>),
    Sleep(u64),
}

/// Batches with the usual 12 ms between them.
fn steps(v: Vec<Vec<Ev>>) -> Cmd {
    Cmd::Events(v.into_iter().map(|b| (b, 12)).collect())
}

fn syn(mut v: Vec<Ev>) -> Vec<Ev> {
    v.push((EV_SYN, 0, 0));
    v
}

#[cfg(test)]
fn parse(text: &str, st: &mut State) -> Result<Vec<Cmd>, String> {
    parse_split(text, &[';', '\n'], st)
}

fn parse_split(text: &str, seps: &[char], st: &mut State) -> Result<Vec<Cmd>, String> {
    let mut out = Vec::new();
    for raw in text.split(seps) {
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
                [x, y] => {
                    st.pos = Some((x, y));
                    steps(vec![syn(vec![(EV_ABS, 0, x), (EV_ABS, 1, y)])])
                }
                _ => return Err(format!("input: move X Y, not '{line}'")),
            },
            "glide" => {
                let (x, y, ms) = match nums()?[..] {
                    [x, y] => (x, y, 500),
                    [x, y, ms] if ms >= 0 => (x, y, ms),
                    _ => return Err(format!("input: glide X Y [MS], not '{line}'")),
                };
                let from = st.pos.unwrap_or((x, y));
                st.pos = Some((x, y));
                // About 60 positions a second, eased in and out.
                let n = (ms / 16).max(1);
                let mut v = Vec::new();
                for i in 1..=n {
                    let t = i as f64 / n as f64;
                    let e = t * t * (3.0 - 2.0 * t);
                    let px = from.0 + ((x - from.0) as f64 * e).round() as i32;
                    let py = from.1 + ((y - from.1) as f64 * e).round() as i32;
                    v.push((syn(vec![(EV_ABS, 0, px), (EV_ABS, 1, py)]), (ms / n) as u32));
                }
                Cmd::Events(v)
            }
            "pace" => match nums()?[..] {
                [ms] if (0..=2000).contains(&ms) => {
                    st.pace = ms as u32;
                    continue;
                }
                _ => return Err(format!("input: pace MS, not '{line}'")),
            },
            "click" => {
                let b = button(rest)?;
                steps(vec![syn(vec![(EV_KEY, b, 1)]), syn(vec![(EV_KEY, b, 0)])])
            }
            "doubleclick" => steps(
                (0..2)
                    .flat_map(|_| [syn(vec![(EV_KEY, 0x110, 1)]), syn(vec![(EV_KEY, 0x110, 0)])])
                    .collect(),
            ),
            "down" => steps(vec![syn(vec![(EV_KEY, button(rest)?, 1)])]),
            "up" => steps(vec![syn(vec![(EV_KEY, button(rest)?, 0)])]),
            "drag" => match nums()?[..] {
                [x1, y1, x2, y2] => {
                    let mut v = vec![
                        syn(vec![(EV_ABS, 0, x1), (EV_ABS, 1, y1)]),
                        syn(vec![(EV_KEY, 0x110, 1)]),
                    ];
                    let n = 12;
                    for i in 1..=n {
                        let x = x1 + (x2 - x1) * i / n;
                        let y = y1 + (y2 - y1) * i / n;
                        v.push(syn(vec![(EV_ABS, 0, x), (EV_ABS, 1, y)]));
                    }
                    v.push(syn(vec![(EV_KEY, 0x110, 0)]));
                    st.pos = Some((x2, y2));
                    steps(v)
                }
                _ => return Err(format!("input: drag X1 Y1 X2 Y2, not '{line}'")),
            },
            "scroll" => match nums()?[..] {
                // evdev: positive is away from the user (up).
                [n] => steps(vec![syn(vec![(EV_REL, REL_WHEEL, -n)])]),
                _ => return Err(format!("input: scroll N, not '{line}'")),
            },
            "type" => {
                // "quoted" (to keep spaces at the ends): only a pair around the whole text.
                let text = rest
                    .strip_prefix('"')
                    .and_then(|t| t.strip_suffix('"'))
                    .filter(|t| !t.contains('"'))
                    .unwrap_or(rest);
                let mut v = Vec::new();
                for c in text.chars() {
                    let (shift, code) =
                        char_key(c).ok_or_else(|| format!("input: cannot type '{c}'"))?;
                    // The pace before each key (varied by up to a third), quick within it.
                    st.seed ^= st.seed << 13;
                    st.seed ^= st.seed >> 17;
                    st.seed ^= st.seed << 5;
                    let vary = if st.pace >= 30 {
                        (st.seed % (st.pace / 3 * 2 + 1)) as i64 - (st.pace / 3) as i64
                    } else {
                        0
                    };
                    let before = (st.pace as i64 + vary).max(0) as u32;
                    for (i, b) in tap(&[(shift, code)]).into_iter().enumerate() {
                        v.push((b, if i == 0 { before } else { 12.min(before.max(1)) }));
                    }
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
                steps(tap(&keys))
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
        let st = &mut State {
            pos: None,
            pace: 12,
            seed: 1,
        };
        let c = parse("move 10 20; click; type Hi!; key ctrl+alt+t; sleep 5", st).unwrap();
        assert_eq!(c.len(), 5);
        let Cmd::Events(m) = &c[0] else { panic!() };
        assert_eq!(m[0].0, [(EV_ABS, 0, 10), (EV_ABS, 1, 20), (EV_SYN, 0, 0)]);
        // "Hi!": shift+h, i, shift+1, each pressed and released.
        let Cmd::Events(t) = &c[2] else { panic!() };
        assert_eq!(t.len(), 4 + 2 + 4);
        assert_eq!(t[1].0[0], (EV_KEY, 35, 1));
        // A chord: all pressed, then released in reverse.
        let Cmd::Events(k) = &c[3] else { panic!() };
        let order: Vec<(u16, i32)> = k.iter().map(|b| (b.0[0].1, b.0[0].2)).collect();
        assert_eq!(
            order,
            [(29, 1), (56, 1), (20, 1), (20, 0), (56, 0), (29, 0)]
        );
        assert!(matches!(c[4], Cmd::Sleep(5)));
        assert!(parse("move 1", st).is_err());
        assert!(parse("type é", st).is_err());
        assert!(parse("key hyper", st).is_err());
    }

    #[test]
    fn glide_and_pace() {
        let st = &mut State {
            pos: None,
            pace: 12,
            seed: 1,
        };
        // From the last move, eased, ending exactly on the target.
        let c = parse("move 100 100; glide 300 200 320", st).unwrap();
        let Cmd::Events(g) = &c[1] else { panic!() };
        assert_eq!(g.len(), 20);
        assert_eq!(g.last().unwrap().0[..2], [(EV_ABS, 0, 300), (EV_ABS, 1, 200)]);
        let xs: Vec<i32> = g.iter().map(|b| b.0[0].2).collect();
        assert!(xs.windows(2).all(|w| w[0] <= w[1]));
        // Eased: the first step is shorter than a middle one.
        assert!(xs[0] - 100 < xs[10] - xs[9]);
        assert_eq!(st.pos, Some((300, 200)));
        // Without a known position: a jump.
        let st2 = &mut State {
            pos: None,
            pace: 12,
            seed: 1,
        };
        let c = parse("glide 5 6 100", st2).unwrap();
        let Cmd::Events(g) = &c[0] else { panic!() };
        assert!(g.iter().all(|b| b.0[..2] == [(EV_ABS, 0, 5), (EV_ABS, 1, 6)]));
        // Pace: the wait before each key, varied within a third.
        let c = parse("pace 90; type abcdef", st).unwrap();
        assert_eq!(c.len(), 1);
        let Cmd::Events(t) = &c[0] else { panic!() };
        let before: Vec<u32> = t.iter().step_by(2).map(|b| b.1).collect();
        assert!(before.iter().all(|&w| (60..=120).contains(&w)), "{before:?}");
        assert!(before.windows(2).any(|w| w[0] != w[1]));
    }
}
