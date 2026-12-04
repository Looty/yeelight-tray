//! The glow engine: one worker thread (setup, frame loop, cleanup).
//!
//! The thread parks (0 CPU) while glow is off or paused. While a session runs it owns the strip:
//! GLOW_ACTIVE holds our pid, the strip is in music mode and gets the screen color. Every way out of a
//! session (off, pause, exit, sign-out, socket error, panic) closes the music socket and restores the
//! saved color + brightness. Never set_power / set_default / set_name / cron.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::capture::Capture;
use crate::color::*;
use crate::proto::*;
use crate::util::{self, Paths, Settings};

/// Posted to the tray window whenever the engine state changes.
pub const WM_ENGINE: u32 = WM_APP + 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum EngineState {
    Idle = 0,
    Connecting = 1,
    Glowing = 2,
    Claude = 3,
    StripOff = 4,
    Busy = 5,
    Unreachable = 6,
    Firewall = 7,
    Retrying = 8,
    /// No strip address: none configured and discovery found none (or no strip among several lights).
    NoStrip = 9,
}

impl EngineState {
    pub fn from_u8(v: u8) -> EngineState {
        use EngineState::*;
        match v {
            1 => Connecting,
            2 => Glowing,
            3 => Claude,
            4 => StripOff,
            5 => Busy,
            6 => Unreachable,
            7 => Firewall,
            8 => Retrying,
            9 => NoStrip,
            _ => Idle,
        }
    }

    pub fn name(self) -> &'static str {
        use EngineState::*;
        match self {
            Idle => "idle",
            Connecting => "connecting",
            Glowing => "glowing",
            Claude => "claude",
            StripOff => "strip_off",
            Busy => "strip_busy",
            Unreachable => "unreachable",
            Firewall => "firewall",
            Retrying => "retrying",
            NoStrip => "no_strip",
        }
    }
}

/// State shared between the tray (UI thread) and the engine thread.
pub struct Shared {
    /// glow on && not paused && not suspended && not exiting (set by the UI).
    pub want_run: AtomicBool,
    pub exit: AtomicBool,
    /// The next stop is not a user Off/Pause/Exit (sleep, sign-out, WM_CLOSE): after the restore, do not
    /// hand the endless Claude "working" flow back to the strip, nothing might ever stop it.
    pub quiet_stop: AtomicBool,
    /// Ends a retry wait early (explicit "on" while waiting for the strip).
    pub kick: AtomicBool,
    /// A session holds the strip (until its restore finished).
    pub in_session: AtomicBool,
    /// Pop override (f64 bits); NaN = the intensity preset's pop.
    pop_bits: AtomicU64,
    /// Intensity preset (Mode index).
    mode: AtomicU8,
    /// ini-only tuning (read at start): gamma override, white-balance trim, brightness max.
    gamma: Option<f64>,
    wb: [f64; 3],
    bright_max: f64,
    pub fps: AtomicU32,
    state: AtomicU8,
    /// Last glow color sent (0xRRGGBB), for the tray icon.
    pub rgb: AtomicU32,
    /// Tray window handle (as isize) for WM_ENGINE notifications; 0 = none (selftest).
    pub hwnd: AtomicIsize,
    done: Mutex<bool>,
    cv: Condvar,
}

impl Shared {
    pub fn new(s: &Settings) -> Shared {
        Shared {
            want_run: AtomicBool::new(false),
            exit: AtomicBool::new(false),
            quiet_stop: AtomicBool::new(false),
            kick: AtomicBool::new(false),
            in_session: AtomicBool::new(false),
            pop_bits: AtomicU64::new(s.pop.unwrap_or(f64::NAN).to_bits()),
            mode: AtomicU8::new(s.mode as u8),
            gamma: s.gamma,
            wb: s.wb,
            bright_max: s.bright_max,
            fps: AtomicU32::new(s.fps),
            state: AtomicU8::new(0),
            rgb: AtomicU32::new(0),
            hwnd: AtomicIsize::new(0),
            done: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    /// None = the preset's pop.
    pub fn set_pop(&self, p: Option<f64>) {
        self.pop_bits.store(p.unwrap_or(f64::NAN).to_bits(), SeqCst);
    }

    pub fn set_mode(&self, m: Mode) {
        self.mode.store(m as u8, SeqCst);
    }

    /// This frame's pipeline parameters (no allocation).
    pub fn params(&self) -> Params {
        let pop = f64::from_bits(self.pop_bits.load(SeqCst));
        let mode = Mode::from_index(self.mode.load(SeqCst) as usize);
        Params::new(mode, (!pop.is_nan()).then_some(pop), self.gamma, self.wb, self.bright_max)
    }

    pub fn state(&self) -> EngineState {
        EngineState::from_u8(self.state.load(SeqCst))
    }

    fn set_state(&self, s: EngineState) {
        if self.state.swap(s as u8, SeqCst) != s as u8 {
            let h = self.hwnd.load(SeqCst);
            if h != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_ENGINE, WPARAM(s as usize), LPARAM(0));
                }
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        self.done.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// UI: call after changing want_run / exit.
    pub fn wake(&self) {
        let _g = self.lock();
        self.cv.notify_all();
    }

    fn should_run(&self) -> bool {
        self.want_run.load(SeqCst) && !self.exit.load(SeqCst)
    }

    fn wait_until_wanted(&self) {
        let mut g = self.lock();
        while !self.exit.load(SeqCst) && !self.want_run.load(SeqCst) {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Retry delay that ends early once glow is turned off / paused / exiting, or on a kick.
    fn wait_while_wanted(&self, d: Duration) {
        let deadline = Instant::now() + d;
        let mut g = self.lock();
        self.kick.store(false, SeqCst);
        while self.should_run() && !self.kick.load(SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            g = self.cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        self.kick.store(false, SeqCst);
    }

    fn set_in_session(&self, v: bool) {
        self.in_session.store(v, SeqCst);
        let _g = self.lock();
        self.cv.notify_all();
    }

    /// UI: wait (bounded) until no session holds the strip, i.e. the restore has finished.
    pub fn wait_idle(&self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut g = self.lock();
        while self.in_session.load(SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self.cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    /// UI: wait (bounded) until the engine thread has finished (after `exit`).
    pub fn wait_done(&self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut g = self.lock();
        while !*g {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            g = self.cv.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    fn mark_done(&self) {
        let mut g = self.lock();
        *g = true;
        self.cv.notify_all();
    }
}

pub fn spawn(sh: Arc<Shared>, paths: Paths) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name("glow".into()).stack_size(512 * 1024).spawn(move || engine_main(&sh, &paths))
}

/// Why a session ended.
enum End {
    Stopped,
    StripOff,
    Busy(&'static str),
    Unreachable(String),
    NoStrip(String),
    Firewall,
    Broken(String),
    Error(String),
}

impl End {
    fn describe(&self) -> String {
        match self {
            End::Stopped => "stopped".into(),
            End::StripOff => "strip is off (never turned on); waiting".into(),
            End::Busy(why) => format!("strip busy ({why}); waiting"),
            End::Unreachable(e) => format!("cannot reach the strip: {e}"),
            End::NoStrip(e) => format!("no strip found: {e}; retrying"),
            End::Firewall => "the strip never connected back (Windows Firewall?)".into(),
            End::Broken(e) => format!("connection lost: {e}"),
            End::Error(e) => format!("error: {e}"),
        }
    }

    /// Tray state + retry delay.
    fn retry(&self) -> (EngineState, u64) {
        match self {
            End::Stopped => (EngineState::Idle, 0),
            End::StripOff => (EngineState::StripOff, 30),
            End::Busy(_) => (EngineState::Busy, 30),
            End::Unreachable(_) => (EngineState::Unreachable, 30),
            End::NoStrip(_) => (EngineState::NoStrip, 30),
            End::Firewall => (EngineState::Firewall, 60),
            End::Broken(_) => (EngineState::Retrying, 10),
            End::Error(_) => (EngineState::Retrying, 30),
        }
    }
}

/// The user's own strip state that a failed restore could not put back (with when it failed). The strip
/// still shows the last glow color, so the next session must restore this, not what get_prop reports.
type Debt = Option<(Vec<String>, Instant)>;

/// After this long the user has probably changed the strip themselves: the debt is dropped.
const DEBT_MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// The strip's address, kept between sessions and resolved again after a session could not reach it.
#[derive(Default)]
struct StripAddr {
    /// The address in use and where it came from.
    cur: Option<(Ipv4Addr, StripFrom)>,
    /// An ip-cache.json address that could not be reached: skipped (discovery instead) until a session connects.
    bad_cache: Option<Ipv4Addr>,
    /// What was last written to the log (logged again only when it changes).
    logged: Option<(Ipv4Addr, StripFrom)>,
}

impl StripAddr {
    /// The strip could not be reached: resolve again next time.
    fn forget(&mut self) {
        if let Some((ip, StripFrom::Cache)) = self.cur {
            self.bad_cache = Some(ip);
        }
        self.cur = None;
    }
}

/// How long one SSDP search listens (as in yeelight.js); it ends early once a strip answered.
const DISCOVERY_MS: u64 = 2500;

/// SSDP search for Yeelights, like yeelight.js: sent twice, 300 ms apart. Every light once (by address).
/// Stops as soon as a strip answers or glow is turned off (short receive timeouts keep it abortable).
fn discover(sh: &Shared) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    let Ok(u) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return found };
    let _ = u.set_read_timeout(Some(Duration::from_millis(150)));
    let to = SocketAddr::from((SSDP_GROUP, SSDP_PORT));
    let t0 = Instant::now();
    let _ = u.send_to(SSDP_SEARCH.as_bytes(), to);
    let mut resent = false;
    let mut buf = [0u8; 2048];
    while t0.elapsed() < Duration::from_millis(DISCOVERY_MS) && sh.should_run() {
        if !resent && t0.elapsed() >= Duration::from_millis(300) {
            let _ = u.send_to(SSDP_SEARCH.as_bytes(), to);
            resent = true;
        }
        match u.recv_from(&mut buf) {
            Ok((n, _)) => {
                let Some(f) = parse_ssdp_reply(&String::from_utf8_lossy(&buf[..n])) else { continue };
                let is_strip = f.model.contains("strip");
                if !found.iter().any(|g| g.ip == f.ip) {
                    found.push(f);
                }
                if is_strip {
                    break;
                }
            }
            // Timeout, or a stray ICMP error (ConnectionReset on Windows): keep listening.
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::ConnectionReset | ErrorKind::Interrupted) => {}
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    found
}

fn engine_main(sh: &Shared, paths: &Paths) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let mut next_id = 1u32;
    let mut last_msg = String::new();
    let mut last_music_end: Option<Instant> = None;
    let mut debt: Debt = None;
    let mut addr = StripAddr::default();
    loop {
        sh.wait_until_wanted();
        if sh.exit.load(SeqCst) {
            break;
        }
        sh.set_in_session(true);
        // Our own music session that just ended may still be reported as music_on for a moment.
        let recent_music = last_music_end.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
        let (end, captured) = {
            let mut s = Session::new(sh, paths, &mut next_id, &mut debt, &mut addr);
            let end = catch_unwind(AssertUnwindSafe(|| s.run())).unwrap_or_else(|_| End::Error("internal error (panic)".into()));
            // Hand Claude's "working" flow back only on a user Off / Pause / Exit, never after an error.
            s.handback = matches!(end, End::Stopped) && !sh.quiet_stop.load(SeqCst);
            if catch_unwind(AssertUnwindSafe(|| s.cleanup())).unwrap_or(true) {
                last_music_end = Some(Instant::now());
            }
            (end, s.captured)
        };
        sh.set_in_session(false);
        if captured {
            util::trim_working_set();
        }
        if matches!(end, End::Unreachable(_)) {
            addr.forget(); // the address may have changed (DHCP): ini, cache, discovery again on the next try
        }
        let msg = end.describe();
        if msg != last_msg {
            util::log(&paths.log, &format!("glow: {msg}"));
            last_msg = msg;
        }
        let (state, mut secs) = end.retry();
        if recent_music && matches!(end, End::Busy(_)) {
            secs = 3;
        }
        if !sh.should_run() || secs == 0 {
            sh.set_state(EngineState::Idle);
            if !sh.should_run() {
                last_msg.clear();
            }
            continue;
        }
        sh.set_state(state);
        sh.wait_while_wanted(Duration::from_secs(secs));
        if !sh.should_run() {
            sh.set_state(EngineState::Idle);
            last_msg.clear();
        }
    }
    sh.set_state(EngineState::Idle);
    sh.mark_done();
}

/// Reads whatever is available without blocking. `keep`: append to it (capped), else discard.
/// False if the peer closed the socket or it failed.
fn read_available(s: &TcpStream, mut keep: Option<&mut Vec<u8>>, scratch: &mut [u8]) -> bool {
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let ok = loop {
        match (&*s).read(scratch) {
            Ok(0) => break false,
            Ok(n) => {
                if let Some(buf) = keep.as_deref_mut() {
                    buf.extend_from_slice(&scratch[..n]);
                    if buf.len() > 65536 {
                        buf.clear();
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break true,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break false,
        }
    };
    let _ = s.set_nonblocking(false);
    ok
}

/// Reads lines until the reply to `id` arrives (notifications are skipped). None on timeout/close.
fn read_reply(s: &TcpStream, buf: &mut Vec<u8>, id: u32, timeout_ms: u64) -> Option<String> {
    let t0 = Instant::now();
    let mut tmp = [0u8; 2048];
    loop {
        while let Some(line) = take_line(buf) {
            if is_reply_to(&line, id) {
                return Some(line);
            }
        }
        let el = t0.elapsed().as_millis() as u64;
        if el >= timeout_ms {
            return None;
        }
        let _ = s.set_read_timeout(Some(Duration::from_millis((timeout_ms - el).clamp(1, 200))));
        match (&*s).read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 65536 {
                    buf.clear();
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(_) => return None,
        }
    }
}

fn write_line(mut s: &TcpStream, line: &str) -> std::io::Result<()> {
    let mut b = Vec::with_capacity(line.len() + 2);
    b.extend_from_slice(line.as_bytes());
    b.extend_from_slice(b"\r\n");
    s.write_all(&b)
}

/// The PC's address on the strip's network (UDP connect trick, nothing is sent).
fn local_ip(strip: Ipv4Addr) -> std::io::Result<Ipv4Addr> {
    let u = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    u.connect((strip, PORT))?;
    match u.local_addr()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Ok(ip),
        _ => Err(std::io::Error::other("no IPv4 route to the strip")),
    }
}

/// Watches CLAUDE_STATUS (one metadata read per frame; the file is only re-read when it changed).
/// A "working" line older than 30 minutes is stale (session crashed). DISABLED = nothing to show.
pub(crate) struct ClaudeWatch {
    stamp: Option<u64>,
    /// FILETIME of the source of the current line (for the 30-minute staleness rule).
    line_time: u64,
    enabled: bool,
    last_check: Option<Instant>,
}

const STALE_TICKS: u64 = 30 * 60 * 10_000_000;

impl ClaudeWatch {
    pub(crate) fn new() -> Self {
        ClaudeWatch { stamp: None, line_time: 0, enabled: true, last_check: None }
    }

    /// Session start. CLAUDE_STATUS can be out of date here: while glow was off or paused, status-hook.js
    /// drove the strip itself and did not write it. So start from the hook's own "shown" state
    /// (status-state.json) and follow CLAUDE_STATUS only from its next write. True = `current` is set.
    pub(crate) fn seed(&mut self, paths: &Paths, current: &mut String) -> bool {
        current.clear();
        self.stamp = util::file_mtime(&paths.status_w);
        self.enabled = !util::file_exists_w(&paths.disabled_w);
        self.last_check = Some(Instant::now());
        if !self.enabled {
            return false;
        }
        let Some(t) = fs::metadata(&paths.hook_state).and_then(|m| m.modified()).ok().map(util::filetime_of) else { return false };
        let working = util::filetime_now().saturating_sub(t) <= STALE_TICKS
            && fs::read_to_string(&paths.hook_state).is_ok_and(|j| json_str_value(&j, "shown") == Some("working"));
        if working {
            current.push_str("working (status-state.json)");
            self.line_time = t;
        }
        working
    }

    /// Updates `current` to the logical status line; true if it changed.
    pub(crate) fn poll(&mut self, paths: &Paths, current: &mut String) -> bool {
        if self.last_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.enabled = !util::file_exists_w(&paths.disabled_w);
            self.last_check = Some(Instant::now());
        }
        let synthetic: &str = if !self.enabled {
            if current.is_empty() {
                ""
            } else {
                "idle disabled"
            }
        } else {
            match util::file_mtime(&paths.status_w) {
                // Never written (yet): keep a seeded line until it goes stale.
                None if self.stamp.is_none() => {
                    if current.starts_with("working") && util::filetime_now().saturating_sub(self.line_time) > STALE_TICKS {
                        "idle stale"
                    } else {
                        return false;
                    }
                }
                None => {
                    self.stamp = None;
                    if current.is_empty() {
                        ""
                    } else {
                        "idle missing"
                    }
                }
                Some(w) if Some(w) != self.stamp => {
                    self.stamp = Some(w);
                    let Ok(text) = fs::read_to_string(&paths.status) else { return false };
                    let s = text.trim();
                    let stale = s.starts_with("working") && util::filetime_now().saturating_sub(w) > STALE_TICKS;
                    let line = if stale { "idle stale" } else { s };
                    self.line_time = w;
                    if line != current.as_str() {
                        current.clear();
                        current.push_str(line);
                        return true;
                    }
                    return false;
                }
                Some(_) => {
                    if current.starts_with("working") && util::filetime_now().saturating_sub(self.line_time) > STALE_TICKS {
                        "idle stale"
                    } else {
                        return false;
                    }
                }
            }
        };
        if synthetic != current.as_str() {
            current.clear();
            current.push_str(synthetic);
            return true;
        }
        false
    }
}

struct Session<'a> {
    sh: &'a Shared,
    paths: &'a Paths,
    next_id: &'a mut u32,
    /// The strip's address across sessions; `strip` is this session's copy.
    addr: &'a mut StripAddr,
    strip: Ipv4Addr,
    control: Option<TcpStream>,
    cbuf: Vec<u8>,
    music: Option<TcpStream>,
    listener: Option<TcpListener>,
    saved: Option<Vec<String>>,
    /// Restore debt carried across sessions (see `Debt`).
    debt: &'a mut Debt,
    /// `saved` came from the debt: restore it even if this session never reached music mode.
    adopted_debt: bool,
    music_started: bool,
    owns_active: bool,
    /// The strip showed Claude's "working" flow (not a finish) when the session ended.
    claude_working: bool,
    /// Set by engine_main before cleanup: the session ended by a user Off / Pause / Exit.
    handback: bool,
    /// The screen capture ran (its GDI memory can be trimmed afterwards).
    captured: bool,
    out: String,
}

macro_rules! tx {
    ($e:expr) => {
        if let Err(e) = $e {
            return End::Broken(format!("music socket broke: {e}"));
        }
    };
}

impl<'a> Session<'a> {
    fn new(sh: &'a Shared, paths: &'a Paths, next_id: &'a mut u32, debt: &'a mut Debt, addr: &'a mut StripAddr) -> Self {
        Session {
            sh,
            paths,
            next_id,
            addr,
            strip: Ipv4Addr::UNSPECIFIED,
            control: None,
            cbuf: Vec::with_capacity(4096),
            music: None,
            listener: None,
            saved: None,
            debt,
            adopted_debt: false,
            music_started: false,
            owns_active: false,
            claude_working: false,
            handback: false,
            captured: false,
            out: String::with_capacity(256),
        }
    }

    /// Reserves `n` consecutive message ids (kept below a million so messages stay short).
    fn ids(&mut self, n: u32) -> u32 {
        if *self.next_id + n > 999_999 {
            *self.next_id = 1;
        }
        let id = *self.next_id;
        *self.next_id += n;
        id
    }

    /// True when the session must not send any further state-changing command.
    fn abort(&self) -> bool {
        !self.sh.should_run()
    }

    fn send_control(&mut self, line: &str) -> std::io::Result<()> {
        match self.control.as_ref() {
            Some(c) => write_line(c, line),
            None => Err(std::io::Error::other("no control connection")),
        }
    }

    fn read_control_reply(&mut self, id: u32, ms: u64) -> Option<String> {
        let c = self.control.as_ref()?;
        read_reply(c, &mut self.cbuf, id, ms)
    }

    /// Sends one command on the music socket. No allocation.
    fn send(&mut self, method: &str, params: std::fmt::Arguments) -> std::io::Result<()> {
        let id = self.ids(1);
        self.out.clear();
        write_cmd(&mut self.out, id, method, params);
        self.out.push_str("\r\n");
        match self.music.as_mut() {
            Some(m) => m.write_all(self.out.as_bytes()),
            None => Err(std::io::Error::other("no music socket")),
        }
    }

    /// The strip's address: `strip_host` in the ini, else ip-cache.json, else SSDP discovery. Logged when it
    /// (or where it came from) changed.
    fn resolve_strip(&mut self) -> Result<Ipv4Addr, End> {
        let ini = fs::read_to_string(&self.paths.ini).ok();
        let cache = fs::read_to_string(&self.paths.ip_cache).ok();
        let host = ini.as_deref().and_then(|t| util::ini_value(t, "strip_host"));
        let mut found = configured_strip(host, cache.as_deref(), self.addr.bad_cache).map_err(End::NoStrip)?;
        let mut model = String::new();
        if found.is_none() {
            let lights = discover(self.sh);
            if self.abort() {
                return Err(End::Stopped);
            }
            // Discovery can miss (multicast out of another adapter): then keep retrying the cached address.
            let skipped = cache.as_deref().and_then(strip_from_cache).filter(|ip| Some(*ip) == self.addr.bad_cache);
            let Some(f) = pick_strip(&lights) else {
                if let Some(ip) = skipped {
                    self.addr.cur = Some((ip, StripFrom::Cache));
                    return Ok(ip);
                }
                return Err(End::NoStrip(if lights.is_empty() {
                    "no Yeelight answered the discovery search".into()
                } else {
                    format!("{} lights answered, none is a strip (set strip_host in yeelight-tray.ini)", lights.len())
                }));
            };
            found = Some((f.ip, StripFrom::Discovery));
            model = format!(", model {}", f.model);
        }
        let Some((ip, from)) = found else { return Err(End::NoStrip("no address".into())) };
        self.addr.cur = Some((ip, from));
        if self.addr.logged != Some((ip, from)) {
            self.addr.logged = Some((ip, from));
            util::log(&self.paths.log, &format!("glow: strip {ip} (from {}{model})", from.describe()));
        }
        Ok(ip)
    }

    fn run(&mut self) -> End {
        self.sh.set_state(EngineState::Connecting);
        self.strip = match self.addr.cur {
            Some((ip, _)) => ip,
            None => match self.resolve_strip() {
                Ok(ip) => ip,
                Err(end) => return end,
            },
        };
        let fps = self.sh.fps.load(SeqCst).clamp(5, 60);

        // --- control connection, read state ---
        let addr = SocketAddr::from((self.strip, PORT));
        let ctl = match TcpStream::connect_timeout(&addr, Duration::from_millis(3000)) {
            Ok(s) => s,
            Err(e) => return End::Unreachable(format!("{} ({e})", self.strip)),
        };
        let _ = ctl.set_nodelay(true);
        let _ = ctl.set_write_timeout(Some(Duration::from_millis(1500)));
        self.control = Some(ctl);
        let id = self.ids(1);
        if let Err(e) = self.send_control(&cmd(id, "get_prop", &get_prop_params())) {
            return End::Unreachable(format!("{} ({e})", self.strip));
        }
        let reply = self.read_control_reply(id, 3000);
        let props = match reply.as_deref().and_then(parse_result) {
            Some(p) if p.len() >= 8 => p, // restore needs the first 8; music_on is checked if present
            _ => return End::Error(format!("the strip did not answer get_prop ({})", reply.as_deref().unwrap_or("timeout"))),
        };
        self.addr.bad_cache = None; // reached it: ip-cache.json is trusted again
        if props[0] != "on" {
            return End::StripOff; // never turned on
        }
        if props.len() > 8 && props[8] == "1" {
            return End::Busy("already in music mode, another program is streaming to it");
        }
        if self.abort() {
            return End::Stopped;
        }
        // GLOW_ACTIVE: never take over from another live glow process, even mid-startup.
        let me = std::process::id();
        // A leftover file whose pid now belongs to an unrelated program is overwritten below.
        let other = util::read_pid(&self.paths.active);
        if other != 0 && other != me && util::glow_owner_alive(other) {
            return End::Busy("another glow process owns it (GLOW_ACTIVE)");
        }
        if fs::write(&self.paths.active, me.to_string()).is_ok() {
            self.owns_active = true;
        }
        // An earlier restore failed: the strip still shows our glow color, so keep the state saved before it.
        if self.debt.as_ref().is_some_and(|(_, t)| t.elapsed() > DEBT_MAX_AGE) {
            *self.debt = None;
            util::log(&self.paths.log, "glow: dropping the state an earlier restore could not put back (too old)");
        }
        match self.debt.as_ref() {
            Some((p, _)) => {
                self.saved = Some(p.clone());
                self.adopted_debt = true;
                util::log(&self.paths.log, "glow: the last restore failed; will restore the state saved before it");
            }
            None => self.saved = Some(props.clone()),
        }

        if props[7] == "1" {
            let id = self.ids(1);
            if self.send_control(&cmd(id, "stop_cf", "")).is_ok() {
                // restores the user's own state
                self.read_control_reply(id, 1500);
            }
        }

        // --- music mode: the strip connects back to us ---
        let local = match local_ip(self.strip) {
            Ok(ip) => ip,
            Err(e) => return End::Unreachable(format!("no local address ({e})")),
        };
        let listener = match TcpListener::bind((local, 0)) {
            Ok(l) => l,
            Err(e) => return End::Error(format!("cannot listen on {local}: {e}")),
        };
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        if listener.set_nonblocking(true).is_err() || port == 0 {
            return End::Error("listener setup failed".into());
        }
        self.listener = Some(listener);
        let music_id = self.ids(1);
        if self.abort() {
            return End::Stopped;
        }
        self.music_started = true; // from here on, cleanup restores the saved state
        if let Err(e) = self.send_control(&cmd(music_id, "set_music", &format!("1,\"{local}\",{port}"))) {
            return End::Broken(format!("control connection: {e}"));
        }

        let t0 = Instant::now();
        let mut scratch = [0u8; 2048];
        while self.music.is_none() && t0.elapsed() < Duration::from_millis(6000) {
            if self.abort() {
                return End::Stopped;
            }
            if let Some(c) = self.control.as_ref() {
                read_available(c, Some(&mut self.cbuf), &mut scratch);
            }
            while let Some(line) = take_line(&mut self.cbuf) {
                if is_reply_to(&line, music_id) && is_error(&line) {
                    return End::Error(format!("the strip rejected music mode: {line}"));
                }
            }
            let accepted = self.listener.as_ref().map(|l| l.accept());
            if let Some(Ok((s, peer))) = accepted {
                if peer.ip() == IpAddr::V4(self.strip) {
                    self.music = Some(s);
                } // anything else is dropped: only the strip may connect
                continue;
            }
            thread::sleep(Duration::from_millis(50));
        }
        self.listener = None;
        if self.abort() {
            return End::Stopped;
        }
        let Some(m) = self.music.as_ref() else { return End::Firewall };
        // An accepted socket inherits the listener's non-blocking mode on Windows.
        let _ = m.set_nonblocking(false);
        let _ = m.set_nodelay(true);
        let _ = m.set_write_timeout(Some(Duration::from_millis(1500)));
        util::log(&self.paths.log, &format!("glow: music mode on, strip {} -> {local}:{port}, {fps} fps", self.strip));
        self.sh.set_state(EngineState::Glowing);
        self.frame_loop(fps)
    }

    fn frame_loop(&mut self, fps: u32) -> End {
        let interval = 1000.0 / fps as f64;
        // The strip's own fade spans at least 2 frames, so consecutive fades overlap into one glide at any fps.
        let smooth_ms = ((interval * 2.0).round_ties_even() as i32).max(67);

        // Ambient pipeline (docs/ambient-algorithm.md): crop, colour of interest, spring, cut detector.
        // Boxed: its state is a few KB, kept off the engine thread's small stack.
        let mut amb = Box::new(Ambient::new());
        let mut last_frame: Option<Instant> = None;
        // The filtered glow color; the Claude "finished" flow glides back to it.
        let (mut hue_u, mut sat, mut bri) = (0.0f64, 0.0f64, 50.0f64);
        let (mut sent_hue, mut sent_sat, mut sent_bright) = (-1i32, -1i32, -1i32);

        // Claude status has priority (see status-hook.js): drawn over the music socket.
        let mut claude = ClaudeWatch::new();
        let mut claude_line = String::with_capacity(64);
        let mut seeded = claude.seed(self.paths, &mut claude_line);
        let mut paused = false;
        let (mut finish_until, mut last_keepalive) = (-1i64, 0i64);

        let (mut sends, mut frames, mut cap_ms, mut an_us) = (0u32, 0u32, 0.0f64, 0.0f64);
        let clock = Instant::now();
        let (mut last_stats, mut last_send) = (0i64, 0i64);
        let mut next = 0.0f64;
        let mut scratch = [0u8; 1024];

        let Some(mut cap) = Capture::new() else { return End::Error("screen capture unavailable".into()) };
        self.captured = true;
        let ms = |c: &Instant| c.elapsed().as_millis() as i64;

        loop {
            if self.abort() {
                return End::Stopped;
            }
            let music_ok = self.music.as_ref().is_some_and(|m| read_available(m, None, &mut scratch));
            if !music_ok {
                return End::Broken("music socket closed by the strip".into());
            }
            // Control replies are ignored; drain so buffers never fill. Losing it is harmless.
            let control_ok = self.control.as_ref().map(|c| read_available(c, None, &mut scratch));
            if control_ok == Some(false) {
                self.control = None;
            }

            // ---- Claude status (priority) ----
            let now0 = ms(&clock);
            let changed = claude.poll(self.paths, &mut claude_line);
            if std::mem::take(&mut seeded) || changed {
                if claude_line.starts_with("working") {
                    tx!(self.send("start_cf", format_args!("0,1,\"{WORKING_FLOW}\"")));
                    paused = true;
                    finish_until = -1;
                } else if claude_line.starts_with("finished") && paused {
                    // green glide, hold, glide back to the current glow color, then resume glow
                    let back = hs_to_rgb(hue_u, sat);
                    let bb = (bri.round_ties_even() as i32).clamp(1, 100);
                    tx!(self.send("start_cf", format_args!("{}", finished_params(back, bb))));
                    finish_until = now0 + 9300;
                } else if paused && finish_until < 0 {
                    tx!(self.send("stop_cf", format_args!(""))); // idle without a finish (session closed)
                    paused = false;
                    (sent_hue, sent_sat, sent_bright) = (-1, -1, -1);
                    amb.restart();
                }
            }
            if paused && finish_until >= 0 && now0 >= finish_until {
                paused = false; // resume glow
                finish_until = -1;
                (sent_hue, sent_sat, sent_bright) = (-1, -1, -1);
                amb.restart(); // snap to the current screen; the 800 ms first-send fade glides there
            }
            if paused && now0 - last_keepalive > 20000 {
                tx!(self.send("get_prop", format_args!("\"power\""))); // read-only keepalive, doesn't disturb the flow
                last_keepalive = now0;
            }
            self.sh.set_state(if paused { EngineState::Claude } else { EngineState::Glowing });
            self.claude_working = paused && finish_until < 0 && claude_line.starts_with("working");

            let mut ok_cap = false;
            if !paused {
                let t0 = Instant::now();
                ok_cap = cap.grab();
                cap_ms += t0.elapsed().as_secs_f64() * 1000.0;
                frames += 1;
            }

            if ok_cap {
                let params = self.sh.params();
                let now_i = Instant::now();
                let dt = last_frame.map_or(interval / 1000.0, |t| now_i.duration_since(t).as_secs_f64()).clamp(0.001, 0.1);
                last_frame = Some(now_i);
                let out = amb.step(cap.pixels(), dt, &params);
                an_us += now_i.elapsed().as_secs_f64() * 1e6;
                // Written back every frame: the Claude "finished" flow reads them.
                (hue_u, sat, bri) = (out.h, out.s, out.bright);

                // Dead zone (per preset): only real changes are sent. A confirmed cut sends any change of 1 unit;
                // at rest the settle flush narrows the dead zone so the light does not park off-target.
                let pr = &params.preset;
                let (h_out, s_out, b_out) = out.quantized();
                let (send_hsv, send_bri) = pr.sends(&out, (h_out, s_out, b_out), (sent_hue, sent_sat, sent_bright));
                // first change / resume: gentle glide; a cut: the preset's cut fade
                let d = if sent_hue < 0 {
                    800
                } else if out.cut {
                    pr.cut_fade_ms.max(30)
                } else {
                    smooth_ms
                };
                if send_hsv {
                    tx!(self.send("set_hsv", format_args!("{h_out},{s_out},\"smooth\",{d}")));
                    sent_hue = h_out;
                    sent_sat = s_out;
                    self.sh.rgb.store(hs_to_rgb(h_out as f64, s_out as f64 / 100.0), SeqCst);
                    sends += 1;
                    last_send = ms(&clock);
                }
                if send_bri {
                    tx!(self.send("set_bright", format_args!("{b_out},\"smooth\",{d}")));
                    sent_bright = b_out;
                    sends += 1;
                    last_send = ms(&clock);
                } else if ms(&clock) - last_send > 20000 {
                    // keepalive on a static screen: same brightness, no visible change
                    tx!(self.send("set_bright", format_args!("{sent_bright},\"smooth\",{smooth_ms}")));
                    sends += 1;
                    last_send = ms(&clock);
                }
            }

            let now_ms = ms(&clock);
            if now_ms - last_stats >= 60_000 {
                let secs = (now_ms - last_stats) as f64 / 1000.0;
                util::log(
                    &self.paths.log,
                    &format!(
                        "stats fps={:.1} capture_ms={:.1} sends/s={:.1} rgb={:06X} bright={}{} analysis_us={:.0} mode={} border={}x{} static_cells={} source={}",
                        frames as f64 / secs,
                        if frames > 0 { cap_ms / frames as f64 } else { 0.0 },
                        sends as f64 / secs,
                        self.sh.rgb.load(SeqCst),
                        sent_bright,
                        if paused { " (claude)" } else { "" },
                        if frames > 0 { an_us / frames as f64 } else { 0.0 },
                        Mode::from_index(self.sh.mode.load(SeqCst) as usize).name(),
                        amb.border().0,
                        amb.border().1,
                        amb.hud().0,
                        amb.hud().1.name()
                    ),
                );
                (frames, sends, cap_ms, an_us, last_stats) = (0, 0, 0.0, 0.0, now_ms);
            }

            next += interval;
            let now = clock.elapsed().as_secs_f64() * 1000.0;
            if next < now - interval {
                next = now; // fell behind (system busy): don't burst
            }
            if next > now {
                thread::sleep(Duration::from_secs_f64((next - now) / 1000.0));
            }
        }
    }

    /// One restore attempt on a fresh connection. True if every restore command was answered without error.
    /// `handback`: then start Claude's "working" flow the way status-hook.js does (action 0, so the hook's
    /// later finish / stop_cf returns the strip to the restored state). Its reply does not count toward the result.
    fn restore_once(&mut self, saved: &[String], handback: bool) -> bool {
        self.control = None;
        let addr = SocketAddr::from((self.strip, PORT));
        let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(1000)) else { return false };
        let _ = s.set_nodelay(true);
        let _ = s.set_write_timeout(Some(Duration::from_millis(1500)));
        let id = self.ids(3);
        let mut buf = Vec::new();
        let mut ok = true;
        for (i, c) in restore_cmds(saved, id).iter().enumerate() {
            if write_line(&s, c).is_err() {
                ok = false;
                break;
            }
            match read_reply(&s, &mut buf, id + i as u32, 500) {
                Some(r) if !is_error(&r) => {}
                _ => ok = false,
            }
        }
        if ok && handback && write_line(&s, &cmd(id + 2, "start_cf", &handback_params())).is_ok() {
            let _ = read_reply(&s, &mut buf, id + 2, 500); // rejected harmlessly if the strip is off
        }
        let _ = s.shutdown(Shutdown::Both);
        ok
    }

    /// Always runs after `run`: end music mode, restore the saved state, release GLOW_ACTIVE.
    /// True if this session had put the strip in music mode.
    fn cleanup(&mut self) -> bool {
        let had_music = self.music_started;
        // 1) Closing the music socket ends music mode.
        if let Some(m) = self.music.take() {
            let _ = m.shutdown(Shutdown::Both);
        }
        self.listener = None;
        // 2) Restore on a control connection, only if we changed anything (or an earlier session did and
        //    its restore failed). A failed restore is kept as debt for the next session.
        if self.music_started || self.adopted_debt {
            if let Some(saved) = self.saved.take() {
                let handback = self.music_started && self.handback && self.claude_working;
                let t = Instant::now();
                let mut ok = self.restore_once(&saved, handback);
                if !ok && t.elapsed() < Duration::from_millis(1500) {
                    thread::sleep(Duration::from_millis(300));
                    ok = self.restore_once(&saved, handback);
                }
                if ok {
                    *self.debt = None;
                    util::log(&self.paths.log, if handback { "glow: strip restored, Claude working flow handed back" } else { "glow: strip restored" });
                } else {
                    *self.debt = Some((saved, Instant::now()));
                    util::log(&self.paths.log, "glow: restore FAILED (strip unreachable?); will restore it on the next connection");
                }
            }
            self.music_started = false;
            self.adopted_debt = false;
        }
        if let Some(c) = self.control.take() {
            let _ = c.shutdown(Shutdown::Both);
        }
        if self.owns_active && util::read_pid(&self.paths.active) == std::process::id() {
            util::try_delete(&self.paths.active);
        }
        self.owns_active = false;
        had_music
    }
}
