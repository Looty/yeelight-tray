//! Data dir paths, small file helpers, local time, process checks, the log and the settings file.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use crate::color::Mode;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Every file the app shares with the Node scripts lives next to the exe.
#[derive(Clone)]
pub struct Paths {
    pub active: PathBuf,
    pub stop: PathBuf,
    pub status: PathBuf,
    pub disabled: PathBuf,
    pub ini: PathBuf,
    pub log: PathBuf,
    pub ip_cache: PathBuf,
    /// status-hook.js state ({"shown": "working" | "idle" | ...}).
    pub hook_state: PathBuf,
    /// Wide copies for the per-frame checks (no allocation per call).
    pub status_w: Vec<u16>,
    pub disabled_w: Vec<u16>,
}

impl Paths {
    pub fn new(dir: PathBuf) -> Paths {
        let j = |n: &str| dir.join(n);
        let status = j("CLAUDE_STATUS");
        let disabled = j("DISABLED");
        Paths {
            active: j("GLOW_ACTIVE"),
            stop: j("GLOW_STOP"),
            ini: j("yeelight-tray.ini"),
            log: j("yeelight-tray.log"),
            ip_cache: j("ip-cache.json"),
            hook_state: j("status-state.json"),
            status_w: wide_path(&status),
            disabled_w: wide_path(&disabled),
            status,
            disabled,
        }
    }

    pub fn from_exe() -> Paths {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        Paths::new(dir)
    }
}

/// Last write time (FILETIME ticks, 100ns since 1601) of a file, None if it does not exist.
/// No allocation: takes a nul-terminated wide path.
pub fn file_mtime(path_w: &[u16]) -> Option<u64> {
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    unsafe {
        GetFileAttributesExW(PCWSTR(path_w.as_ptr()), GetFileExInfoStandard, &mut data as *mut _ as *mut core::ffi::c_void).ok()?;
    }
    let ft = data.ftLastWriteTime;
    Some(((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64)
}

pub fn file_exists_w(path_w: &[u16]) -> bool {
    file_mtime(path_w).is_some()
}

pub fn try_delete(p: &Path) {
    let _ = fs::remove_file(p);
}

/// Seconds since 1970 (wall clock).
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A wall-clock time as FILETIME ticks (100ns since 1601).
pub fn filetime_of(t: SystemTime) -> u64 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() + 11_644_473_600) * 10_000_000 + d.subsec_nanos() as u64 / 100
}

pub fn filetime_now() -> u64 {
    filetime_of(SystemTime::now())
}

fn local_from_unix(unix: u64) -> Option<SYSTEMTIME> {
    let t = (unix + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some(local)
}

pub fn fmt_hhmm(hour: u16, minute: u16) -> String {
    format!("{hour:02}:{minute:02}")
}

/// Local "HH:MM" of a unix time.
pub fn local_hhmm(unix: u64) -> String {
    match local_from_unix(unix) {
        Some(t) => fmt_hhmm(t.wHour, t.wMinute),
        None => "?".to_string(),
    }
}

/// Local "YYYY-MM-DDTHH:MM:SS" now.
pub fn local_stamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

pub fn read_pid(p: &Path) -> u32 {
    fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// True if an image path is one of the glow programs that write GLOW_ACTIVE (yeelight-tray.exe, or an older
/// glow program named glow.exe, kept for compatibility).
pub fn is_glow_image(path: &str) -> bool {
    let file = path.rsplit(['\\', '/']).next().unwrap_or("");
    file.eq_ignore_ascii_case("glow.exe") || file.eq_ignore_ascii_case("yeelight-tray.exe")
}

/// True if the GLOW_ACTIVE owner `pid` is a running glow process. A pid that
/// was reused by an unrelated program after a crash does not count. Pure check, deletes nothing.
/// Access denied counts as alive (like Node's EPERM), and so does a name that cannot be read.
pub fn glow_owner_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let mut code = 0u32;
                let running = GetExitCodeProcess(h, &mut code).is_err() || code == 259; // STILL_ACTIVE
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                let is_glow = match QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) {
                    Ok(()) => is_glow_image(&String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])),
                    Err(_) => true, // cannot tell: keep the old behavior
                };
                let _ = CloseHandle(h);
                running && is_glow
            }
            Err(_) => GetLastError() == ERROR_ACCESS_DENIED,
        }
    }
}

/// Hands the memory GDI mapped in for the screen readback back to Windows once capturing stops
/// (otherwise the idle tray keeps a ~20 MB working set). Pages fault back in when needed.
pub fn trim_working_set() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

// ---- log ----------------------------------------------------------------

const LOG_CAP: u64 = 64 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

/// Appends one line ("<local time> <msg>"). Over ~64KB the file is rotated to .log.1 (one old copy).
pub fn log(path: &Path, msg: &str) {
    let _g = LOG_LOCK.lock();
    if fs::metadata(path).map(|m| m.len() > LOG_CAP).unwrap_or(false) {
        let old = path.with_extension("log.1");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(path, &old);
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = write!(f, "{} {}\r\n", local_stamp(), msg);
    }
}

// ---- settings -----------------------------------------------------------

/// Pop menu overrides. "Normal" is no override: the intensity preset's own pop.
pub const POP_OFF: f64 = 1.0;
pub const POP_STRONG: f64 = 2.3;
/// What "Normal" stored before the intensity presets; read back as "preset default".
const POP_OLD_NORMAL: f64 = 1.7;

/// The keys `Settings` owns, in the order a new ini lists them.
const KEYS: [&str; 8] = ["glow_on_start", "always_glow_on_start", "mode", "pop", "gamma", "wb", "bright_max", "fps"];

/// `key = value` of one ini line (key lower case); None for comments and other lines.
fn ini_pair(line: &str) -> Option<(String, &str)> {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with(';') {
        return None;
    }
    let (k, v) = line.split_once('=')?;
    Some((k.trim().to_ascii_lowercase(), v.trim()))
}

/// The value of `key` in ini text (the last one wins, as in `Settings::parse`). For keys the tray reads but
/// never writes, such as `strip_host`.
pub fn ini_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().filter_map(ini_pair).rfind(|(k, _)| k == key).map(|(_, v)| v)
}

/// yeelight-tray.ini: simple key=value lines. Pause is never persisted.
/// `pop` / `gamma` None = the intensity preset's value (written as "default").
/// The tray writes only the keys in `KEYS`; every other line (`strip_host`, comments, unknown keys) is kept.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// The last glow on/off state, remembered across restarts.
    pub glow_on_start: bool,
    /// Start with glow on even if it was off when the tray last ran.
    pub always_glow_on_start: bool,
    pub mode: Mode,
    pub pop: Option<f64>,
    pub gamma: Option<f64>,
    pub wb: [f64; 3],
    pub bright_max: f64,
    pub fps: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            glow_on_start: false,
            always_glow_on_start: false,
            mode: Mode::Moderate,
            pop: None,
            gamma: None,
            wb: [1.0; 3],
            bright_max: 100.0,
            fps: 30,
        }
    }
}

fn parse_bool(v: &str) -> bool {
    matches!(v, "1" | "true" | "on" | "yes")
}

fn parse_f64(v: &str) -> Option<f64> {
    v.parse::<f64>().ok().filter(|f| f.is_finite())
}

fn is_default_word(v: &str) -> bool {
    v.is_empty() || ["default", "normal", "preset"].iter().any(|w| v.eq_ignore_ascii_case(w))
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map_or_else(|| "default".to_string(), |f| f.to_string())
}

impl Settings {
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for (k, v) in text.lines().filter_map(ini_pair) {
            match k.as_str() {
                "glow_on_start" => s.glow_on_start = parse_bool(v),
                "always_glow_on_start" => s.always_glow_on_start = parse_bool(v),
                "mode" => {
                    if let Some(m) = Mode::parse(v) {
                        s.mode = m;
                    }
                }
                "pop" => {
                    if is_default_word(v) {
                        s.pop = None;
                    } else if let Some(p) = parse_f64(v) {
                        s.pop = if (p - POP_OLD_NORMAL).abs() < 1e-6 { None } else { Some(p.clamp(1.0, 3.0)) };
                    }
                }
                "gamma" => {
                    if is_default_word(v) {
                        s.gamma = None;
                    } else if let Some(g) = parse_f64(v) {
                        s.gamma = if g <= 0.0 { None } else { Some(g.clamp(0.3, 3.0)) };
                    }
                }
                "wb" => {
                    let mut it = v.split(',').map(|x| parse_f64(x.trim()));
                    if let (Some(Some(r)), Some(Some(g)), Some(Some(b)), None) = (it.next(), it.next(), it.next(), it.next()) {
                        s.wb = [r, g, b].map(|c| c.clamp(0.05, 4.0));
                    }
                }
                "bright_max" => {
                    if let Some(b) = parse_f64(v) {
                        s.bright_max = b.round_ties_even().clamp(1.0, 100.0);
                    }
                }
                "fps" => {
                    if let Ok(f) = v.parse::<u32>() {
                        s.fps = f.clamp(5, 60);
                    }
                }
                _ => {}
            }
        }
        s
    }

    /// Whether glow is on when the tray starts.
    pub fn starts_glowing(&self) -> bool {
        self.glow_on_start || self.always_glow_on_start
    }

    /// The written value of each key in `KEYS`.
    fn values(&self) -> [String; KEYS.len()] {
        [
            u8::from(self.glow_on_start).to_string(),
            u8::from(self.always_glow_on_start).to_string(),
            self.mode.name().to_string(),
            fmt_opt(self.pop),
            fmt_opt(self.gamma),
            format!("{},{},{}", self.wb[0], self.wb[1], self.wb[2]),
            self.bright_max.to_string(),
            self.fps.to_string(),
        ]
    }

    /// A fresh ini with every key.
    pub fn format(&self) -> String {
        self.merge_into("")
    }

    /// `text` (the ini on disk) with this struct's keys set: their lines are replaced in place (every
    /// duplicate too), missing ones appended; any other line is kept as it is.
    pub fn merge_into(&self, text: &str) -> String {
        let vals = self.values();
        let mut seen = [false; KEYS.len()];
        let mut out = String::with_capacity(text.len() + 128);
        for line in text.lines() {
            match ini_pair(line).and_then(|(k, _)| KEYS.iter().position(|&n| n == k)) {
                Some(i) => {
                    seen[i] = true;
                    let _ = write!(out, "{}={}\r\n", KEYS[i], vals[i]);
                }
                None => {
                    out.push_str(line);
                    out.push_str("\r\n");
                }
            }
        }
        for (i, key) in KEYS.iter().enumerate().filter(|&(i, _)| !seen[i]) {
            let _ = write!(out, "{key}={}\r\n", vals[i]);
        }
        out
    }

    pub fn load(path: &Path) -> Settings {
        fs::read_to_string(path).map(|t| Settings::parse(&t)).unwrap_or_default()
    }

    /// Writes all of this struct's keys, keeping the file's other lines.
    pub fn save(&self, path: &Path) {
        let me = *self;
        Settings::save_merged(path, self, |s| *s = me);
    }

    /// Applies `f` to what is on disk now and saves that, so hand edits made since startup (gamma, wb, ...)
    /// survive a menu change, and so do the lines the tray does not own (`strip_host`, comments).
    /// `fallback` (the in-memory copy) is the base when there is no file. A file that exists but cannot be
    /// read (locked) is left alone.
    pub fn save_merged(path: &Path, fallback: &Settings, f: impl FnOnce(&mut Settings)) {
        let old = match fs::read(path) {
            Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return,
        };
        let mut s = old.as_deref().map_or(*fallback, Settings::parse);
        f(&mut s);
        let _ = fs::write(path, s.merge_into(old.as_deref().unwrap_or("")));
    }
}
