//! Pan/tilt of the enlarged camera through ONVIF, on its own thread (the window never waits
//! on the network): at start the media profile and the presets, then the window's commands
//! in order. Moves are continuous with a 10 s limit (a lost Stop cannot leave the camera
//! turning); a run of moves queued while one was in flight collapses to the last.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use cctv::config::Camera;
use cctv::onvif::{self, Preset};
use vibe_rt::channel::Channel;
use vibe_rt::net::{Ipv4Addr, SocketAddr, TcpStream};
use vibe_rt::secret::SecretBuf;
use vibe_rt::sync::{Condvar, Mutex};
use vibe_rt::time::{DateTime, Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(4);
/// Reply size limit (a GetProfiles answer is a few KB).
const REPLY_MAX: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    /// Velocities -1..=1, right and up positive.
    Move(f32, f32),
    Stop,
    Goto(String),
    /// Saves the current position under this name.
    Save(String),
    /// Removes the preset with this token.
    Remove(String),
    /// Turns towards a point of the picture: its offset from the centre in fractions of the
    /// picture (-0.5..=0.5; right and down positive).
    Center(f32, f32),
}

pub struct State {
    pub quit: bool,
    cmds: VecDeque<Cmd>,
    /// The camera answered and has a PTZ profile.
    pub ready: bool,
    pub presets: Vec<Preset>,
    /// The last problem, for the status line.
    pub error: Option<String>,
    /// Something changed since the window last looked.
    pub changed: bool,
}

pub struct Ptz {
    pub state: Mutex<State>,
    cv: Condvar,
    wake: Channel,
}

impl Ptz {
    pub fn new(wake: Channel) -> Arc<Ptz> {
        Arc::new(Ptz {
            state: Mutex::new(State { quit: false, cmds: VecDeque::new(), ready: false, presets: Vec::new(), error: None, changed: false }),
            cv: Condvar::new(),
            wake,
        })
    }

    pub fn send(&self, c: Cmd) {
        let mut s = self.state.lock();
        if matches!(c, Cmd::Move(..)) {
            s.cmds.retain(|x| !matches!(x, Cmd::Move(..)));
        }
        s.cmds.push_back(c);
        drop(s);
        self.cv.notify_all();
    }

    pub fn stop(&self) {
        self.state.lock().quit = true;
        self.cv.notify_all();
    }

    fn report(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.state.lock();
        f(&mut s);
        s.changed = true;
        drop(s);
        let _ = self.wake.write(&[1], &mut Vec::new());
    }
}

/// Waits for the network and the clock (set by NTP soon after the network, on a Pi without
/// a clock chip): an ONVIF login carries the time. Up to 30 s each.
fn wait_ready(quit: &dyn Fn() -> bool) {
    crate::stream::wait_network(quit);
    let until = Instant::now() + Duration::from_secs(30);
    while !quit() && created().is_none() && Instant::now() < until {
        vibe_rt::time::sleep(Duration::from_millis(250));
    }
}

fn created() -> Option<String> {
    let t = DateTime::now_utc().ok()?;
    Some(alloc::format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", t.year, t.month, t.day, t.hour, t.minute, t.second))
}

/// One SOAP request to the camera's ONVIF service: the answer's body, or why not.
fn call(cam: &Camera, password: &[u8], body: &str) -> Result<String, String> {
    call_to(cam, password, (&cam.host, onvif::PORT, onvif::PATH), body, "", TIMEOUT)
}

/// One SOAP request to `(host, port, path)` with header elements `extra`, waiting `wait` for
/// the answer.
fn call_to(cam: &Camera, password: &[u8], to: (&str, u16, &str), body: &str, extra: &str, wait: Duration) -> Result<String, String> {
    let (host, port, path) = to;
    let ip = Ipv4Addr::parse(host)
        .map(Ok)
        .unwrap_or_else(|| vibe_rt::net::resolve(host).and_then(|v| v.first().copied().ok_or(vibe_rt::Error::NOT_FOUND)))
        .map_err(|e| alloc::format!("cannot find {host} ({e:?})"))?;
    let mut nonce = [0u8; 16];
    vibe_rt::random::fill(&mut nonce).map_err(|_| String::from("no randomness"))?;
    let created = created().ok_or_else(|| String::from("the clock is not set (needed for the camera's login)"))?;
    let soap = onvif::envelope(&onvif::security_with(&cam.user, password, &nonce, &created, extra), body);
    let mut tcp = TcpStream::connect_timeout(&SocketAddr::v4(ip, port), TIMEOUT).map_err(|e| alloc::format!("cannot reach its ONVIF service ({e:?})"))?;
    tcp.write_all(&onvif::http_post_to(host, port, path, &soap)).map_err(|e| alloc::format!("{e:?}"))?;
    let deadline = Instant::now() + wait;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some((status, b)) = onvif::http_response(&buf, false) {
            return finish(status, b);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(String::from("no answer"));
        }
        tcp.set_read_timeout(Some(deadline - now));
        match tcp.read(&mut chunk) {
            Ok(0) => {
                return match onvif::http_response(&buf, true) {
                    Some((status, b)) => finish(status, b),
                    None => Err(String::from("the answer was cut short")),
                };
            }
            Ok(n) if buf.len() + n <= REPLY_MAX => buf.extend_from_slice(&chunk[..n]),
            Ok(_) => return Err(String::from("the answer is too large")),
            Err(e) => return Err(alloc::format!("{e:?}")),
        }
    }
}

fn finish(status: u16, body: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(body).into_owned();
    if let Some(f) = onvif::fault(&text) {
        return Err(alloc::format!("the camera said: {f}"));
    }
    if !(200..300).contains(&status) {
        return Err(alloc::format!("HTTP {status}"));
    }
    Ok(text)
}

/// What a camera offers: ONVIF (it answered a logged-in request) and pan/tilt (a media profile
/// with a PTZ configuration). For the badges over each picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    pub onvif: bool,
    pub ptz: bool,
}

/// `None` when the camera could not be asked (unreachable for now): asked again later.
pub fn probe(cam: &Camera, password: &[u8]) -> Option<Caps> {
    wait_ready(&|| false);
    for tries in 1..=3 {
        match call(cam, password, &onvif::body::get_profiles()) {
            Ok(x) => return Some(Caps { onvif: true, ptz: x.contains("PTZConfiguration") }),
            // Answered, but not to ONVIF with this login: no badges.
            Err(e) if e.starts_with("the camera said") || e.starts_with("HTTP") => {
                vibe_rt::println!("cctv: {}: ONVIF: {}", cam.name, e);
                return Some(Caps::default());
            }
            Err(e) => {
                if tries == 3 {
                    vibe_rt::println!("cctv: {}: ONVIF: {} (asking again later)", cam.name, e);
                    return None;
                }
                vibe_rt::time::sleep(Duration::from_secs(2));
            }
        }
    }
    None
}

pub fn run(p: Arc<Ptz>, cam: Camera, password: SecretBuf) {
    let pw = password.as_slice();
    wait_ready(&|| p.state.lock().quit);
    // The camera may not be reachable yet (just after start-up): a few tries, apart.
    let mut tries = 0;
    let profile = loop {
        match call(&cam, pw, &onvif::body::get_profiles()).map(|x| onvif::profiles(&x)) {
            Ok(v) if !v.is_empty() => break v[0].clone(),
            Ok(_) => return p.report(|s| s.error = Some(String::from("no media profile"))),
            Err(e) => {
                tries += 1;
                if tries >= 6 || p.state.lock().quit {
                    vibe_rt::println!("cctv: {}: pan/tilt: {}", cam.name, e);
                    return p.report(|s| s.error = Some(e));
                }
                vibe_rt::time::sleep(Duration::from_secs(2));
            }
        }
    };
    let presets = match call(&cam, pw, &onvif::body::get_presets(&profile)) {
        Ok(x) => onvif::presets(&x),
        Err(e) => {
            vibe_rt::println!("cctv: {}: presets: {}", cam.name, e);
            Vec::new()
        }
    };
    vibe_rt::println!("cctv: {}: pan/tilt ready (profile {}, {} preset(s))", cam.name, profile, presets.len());
    p.report(|s| {
        s.ready = true;
        s.presets = presets;
    });
    loop {
        let cmd = {
            let mut s = p.state.lock();
            while !s.quit && s.cmds.is_empty() {
                s = p.cv.wait(s);
            }
            if s.quit {
                break;
            }
            s.cmds.pop_front()
        };
        let Some(cmd) = cmd else { continue };
        if let Cmd::Center(dx, dy) = cmd {
            center(&p, &cam, pw, &profile, dx, dy);
            continue;
        }
        let body = match &cmd {
            Cmd::Center(..) => continue,
            Cmd::Move(x, y) => onvif::body::continuous_move(&profile, *x, *y, 10),
            Cmd::Stop => onvif::body::stop(&profile),
            Cmd::Goto(t) => onvif::body::goto_preset(&profile, t),
            Cmd::Save(name) => onvif::body::set_preset(&profile, name),
            Cmd::Remove(t) => onvif::body::remove_preset(&profile, t),
        };
        let r = call(&cam, pw, &body);
        if let Err(e) = &r {
            vibe_rt::println!("cctv: {}: pan/tilt {:?}: {}", cam.name, cmd, e);
        }
        // The list changed: read it again.
        let presets = match (&cmd, &r) {
            (Cmd::Save(_) | Cmd::Remove(_), Ok(_)) => call(&cam, pw, &onvif::body::get_presets(&profile)).ok().map(|x| onvif::presets(&x)),
            _ => None,
        };
        let err = r.err();
        p.report(|s| {
            s.error = err;
            if let Some(v) = presets {
                s.presets = v;
            }
        });
    }
    // Leaving: never leave it turning.
    let _ = call(&cam, pw, &onvif::body::stop(&profile));
}

/// Click to centre: a relative move towards the point; if the camera refuses relative moves, a
/// short continuous turn instead (its length in proportion to the distance; approximate).
fn center(p: &Ptz, cam: &Camera, pw: &[u8], profile: &str, dx: f32, dy: f32) {
    // The picture spans about a quarter of the pan range on these cameras: half the picture
    // is an eighth of the generic space's -1..1 (approximate; cameras differ).
    let r = call(cam, pw, &onvif::body::relative_move(profile, dx * 0.5, -dy * 0.5));
    let err = match r {
        Ok(_) => None,
        Err(e) => {
            vibe_rt::println!("cctv: {}: relative move: {} (turning instead)", cam.name, e);
            let (sx, sy) = (if dx.abs() > 0.05 { dx.signum() } else { 0.0 }, if dy.abs() > 0.05 { -dy.signum() } else { 0.0 });
            let ms = (dx.abs().max(dy.abs()) * 2400.0) as u64;
            if ms == 0 {
                return;
            }
            let moved = call(cam, pw, &onvif::body::continuous_move(profile, sx * 0.5, sy * 0.5, 5));
            vibe_rt::time::sleep(Duration::from_millis(ms.min(3000)));
            let _ = call(cam, pw, &onvif::body::stop(profile));
            moved.err()
        }
    };
    p.report(|s| s.error = err);
}

/// Motion of one camera: `(camera id, moving)` reported through `out` as it changes.
pub struct Motion {
    pub quit: core::sync::atomic::AtomicBool,
    pub out: Arc<Mutex<Vec<(u32, bool)>>>,
    wake: Channel,
}

impl Motion {
    pub fn new(out: Arc<Mutex<Vec<(u32, bool)>>>, wake: Channel) -> Arc<Motion> {
        Arc::new(Motion { quit: core::sync::atomic::AtomicBool::new(false), out, wake })
    }

    fn quit(&self) -> bool {
        self.quit.load(core::sync::atomic::Ordering::Relaxed)
    }
}

/// Follows `cam`'s ONVIF events (a pull-point subscription, pulled with a long wait) until
/// told to quit; motion starts and ends go to the window. Errors wait and start over.
pub fn watch_motion(m: Arc<Motion>, cam: Camera, password: SecretBuf) {
    let pw = password.as_slice();
    let mut pause = Duration::from_secs(2);
    let begun = Instant::now();
    wait_ready(&|| m.quit());
    while !m.quit() {
        let sub = call(&cam, pw, &onvif::body::create_pull_point(5)).and_then(|x| {
            let a = onvif::subscription_address(&x).ok_or_else(|| String::from("no subscription address"))?;
            match onvif::split_url(&a) {
                Some(u) => Ok((a, u)),
                None => Err(alloc::format!("unusable address {a}")),
            }
        });
        let (addr, (host, port, path)) = match sub {
            Ok(v) => v,
            Err(e) => {
                vibe_rt::println!("cctv: {}: motion events: {}", cam.name, e);
                sleep_unless(&m, pause);
                let cap = if begun.elapsed() < Duration::from_secs(60) { 2 } else { 300 };
                pause = (pause * 2).min(Duration::from_secs(cap));
                continue;
            }
        };
        vibe_rt::println!("cctv: {}: following motion events", cam.name);
        pause = Duration::from_secs(2);
        let header = onvif::addressing(onvif::PULL_ACTION, &addr);
        while !m.quit() {
            // A pull waits up to 10 s for events (and keeps the subscription alive). Some
            // cameras answer at once each time (their current state): at most one a second.
            let began = Instant::now();
            let r = call_to(&cam, pw, (&host, port, &path), &onvif::body::pull_messages(10, 16), &header, Duration::from_secs(15));
            if let Some(rest) = Duration::from_secs(1).checked_sub(began.elapsed()) {
                sleep_unless(&m, rest);
            }
            match r {
                Ok(x) => {
                    if let Some(on) = onvif::motion(&x) {
                        m.out.lock().push((cam.id, on));
                        let _ = m.wake.write(&[1], &mut Vec::new());
                    }
                }
                Err(e) => {
                    vibe_rt::println!("cctv: {}: motion events: {} (subscribing again)", cam.name, e);
                    sleep_unless(&m, pause);
                    break;
                }
            }
        }
    }
}

fn sleep_unless(m: &Motion, d: Duration) {
    let until = Instant::now() + d;
    while !m.quit() && Instant::now() < until {
        vibe_rt::time::sleep(Duration::from_millis(250));
    }
}
