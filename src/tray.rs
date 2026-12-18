//! The tray: hidden window, notification icon, menu, timers, and the glue between the UI and the engine.
//! Everything here runs on the main (UI) thread.

use std::cell::RefCell;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::color::Mode;
use crate::ctl::{self, GlowCtl, IconKind};
use crate::engine::{self, EngineState, Shared, WM_ENGINE};
use crate::util::{self, wide, Paths, Settings};

pub const CLASS: PCWSTR = w!("YeelightTrayWnd");
pub const CMD_MSG_NAME: PCWSTR = w!("YeelightTray.Command.v1");
pub const CMD_ON: usize = 1;
pub const CMD_OFF: usize = 2;
pub const CMD_TOGGLE: usize = 3;
pub const CMD_STATUS: usize = 4;

const WM_TRAY: u32 = WM_APP + 1;
/// Work a sent message could not do because the App was borrowed (wParam REDO_*; lParam 1 = re-posted already).
const WM_REDO: u32 = WM_APP + 3;
const REDO_ICON: usize = 1;
const REDO_SUSPEND: usize = 2;
const REDO_RESUME: usize = 3;
const TIMER_ID: usize = 1;
/// Retries NIM_ADD (Explorer busy or not ready at logon) every 2 s, at most ICON_RETRIES times.
const TIMER_ICON: usize = 2;
const ICON_RETRIES: u32 = 30;
const ICON_ID: u32 = 1;

// Menu command ids.
const ID_INFO: usize = 1;
const ID_GLOW: usize = 2;
const ID_PAUSE30: usize = 3;
const ID_PAUSE60: usize = 4;
const ID_RESUME: usize = 5;
const ID_POP0: usize = 10; // Off, Normal, Strong = 10, 11, 12
const ID_MODE0: usize = 30; // Subtle, Moderate, High, Intense = 30..33
const ID_CLAUDE: usize = 20;
const ID_AUTOSTART: usize = 21;
const ID_ALWAYS_GLOW: usize = 22;
const ID_EXIT: usize = 99;

// WM_POWERBROADCAST
const PBT_SUSPEND: usize = 0x4;
const PBT_RESUMESUSPEND: usize = 0x7;
const PBT_RESUMEAUTOMATIC: usize = 0x12;

static CMD_MSG: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// The engine's shared state, for stopping it when a sent message finds the App borrowed.
static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
/// GetTickCount of the last WM_LBUTTONDBLCLK (0 = none): the button-up that follows it is not a second toggle.
static DBLCLK_TICK: AtomicU32 = AtomicU32::new(0);
/// A re-posted suspend is still queued; a resume that arrives first cancels it.
static SUSPEND_QUEUED: AtomicBool = AtomicBool::new(false);

pub fn cmd_msg() -> u32 {
    let m = CMD_MSG.load(SeqCst);
    if m != 0 {
        return m;
    }
    let m = unsafe { RegisterWindowMessageW(CMD_MSG_NAME) };
    CMD_MSG.store(m, SeqCst);
    m
}

// ---- start with Windows (written only when the user toggles it) -----------

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("YeelightTray");

/// The Run value for this exe: the quoted full path.
fn run_value_for_this_exe() -> Option<String> {
    std::env::current_exe().ok().map(|exe| format!("\"{}\"", exe.display()))
}

/// True if a Run value names the same exe as `me` (case-insensitive, quotes and surrounding spaces ignored).
pub fn run_value_matches(value: &str, me: &str) -> bool {
    let norm = |s: &str| s.trim().trim_matches('"').trim().to_lowercase();
    !value.trim().is_empty() && norm(value) == norm(me)
}

/// The current YeelightTray Run value (REG_SZ / REG_EXPAND_SZ), if any.
fn read_run_value() -> Option<String> {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ, &mut key).is_err() {
            return None;
        }
        let mut ty = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        let mut out = None;
        if RegQueryValueExW(key, RUN_VALUE, None, Some(&mut ty), None, Some(&mut size)).is_ok() && (ty == REG_SZ || ty == REG_EXPAND_SZ) {
            let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
            let mut bytes = (buf.len() * 2) as u32;
            if RegQueryValueExW(key, RUN_VALUE, None, None, Some(buf.as_mut_ptr() as *mut u8), Some(&mut bytes)).is_ok() {
                let n = (bytes as usize / 2).min(buf.len());
                let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
                out = Some(String::from_utf16_lossy(&buf[..end]));
            }
        }
        let _ = RegCloseKey(key);
        out
    }
}

/// Checked only when the Run value starts this exe (not another copy or an old location).
fn autostart_enabled() -> bool {
    match (read_run_value(), run_value_for_this_exe()) {
        (Some(v), Some(me)) => run_value_matches(&v, &me),
        _ => false,
    }
}

/// on: (re)writes the value for this exe, also replacing one that points elsewhere. off: deletes it.
fn set_autostart(on: bool) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ | KEY_WRITE, &mut key).is_err() {
            return;
        }
        if on {
            if let Some(v) = run_value_for_this_exe() {
                let value = wide(&v);
                let bytes = std::slice::from_raw_parts(value.as_ptr() as *const u8, value.len() * 2);
                let _ = RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(key, RUN_VALUE);
        }
        let _ = RegCloseKey(key);
    }
}

// ---- icon -----------------------------------------------------------------

fn make_icon(kind: IconKind, size: i32) -> HICON {
    let xor = crate::icon::icon_pixels(kind, size);
    let stride = ((size + 15) / 16 * 2) as usize; // monochrome rows are WORD aligned
    let and = vec![0u8; stride * size as usize];
    unsafe {
        let hinst: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(Into::into);
        CreateIcon(hinst, size, size, 1, 32, and.as_ptr(), xor.as_ptr()).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default()
    }
}

fn copy_w(dst: &mut [u16], s: &str) {
    let mut n = 0;
    for c in s.encode_utf16() {
        if n + 1 >= dst.len() {
            break;
        }
        dst[n] = c;
        n += 1;
    }
    for d in dst.iter_mut().skip(n) {
        *d = 0;
    }
}

// ---- app state --------------------------------------------------------------

struct App {
    hwnd: HWND,
    sh: Arc<Shared>,
    paths: Paths,
    settings: Settings,
    ctl: GlowCtl,
    suspended: bool,
    exiting: bool,
    icon: HICON,
    icon_kind: Option<IconKind>,
    icon_size: i32,
    tip: String,
    balloon_shown: bool,
    timer_ms: u32,
    /// The notification icon exists (NIM_ADD succeeded); false = the retry timer is adding it.
    icon_added: bool,
    icon_timer: bool,
    icon_retries: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state. None if there is none or it is already borrowed (re-entrancy):
/// timer and engine callers treat that as "skip" (the next tick catches up); sent messages that must not be
/// lost (session end, WM_CLOSE, sleep, TaskbarCreated) fall back to `stop_engine_direct` / `redo_later`.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

impl App {
    fn nid(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.hwnd, uID: ICON_ID, ..Default::default() }
    }

    fn until_hhmm(&self) -> String {
        self.ctl.paused_until.map(util::local_hhmm).unwrap_or_default()
    }

    fn current_view(&self) -> (IconKind, String) {
        let state = self.sh.state();
        (ctl::icon_kind(&self.ctl, state, self.sh.rgb.load(SeqCst)), ctl::tooltip(&self.ctl, &self.until_hhmm(), state))
    }

    fn add_icon(&mut self) {
        if self.exiting {
            return;
        }
        let (kind, tip) = self.current_view();
        if self.icon.is_invalid() || self.icon_kind != Some(kind) {
            let old = self.icon;
            self.icon = make_icon(kind, self.icon_size);
            self.icon_kind = Some(kind);
            if !old.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(old);
                }
            }
        }
        let mut nid = self.nid();
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = self.icon;
        copy_w(&mut nid.szTip, &tip);
        self.tip = tip;
        // NIM_MODIFY covers an icon that is already there (an earlier NIM_ADD that reported a timeout).
        self.icon_added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() };
        if self.icon_added {
            self.stop_icon_retry();
        } else {
            self.arm_icon_retry();
        }
    }

    fn arm_icon_retry(&mut self) {
        if !self.icon_timer && !self.exiting {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_ICON, 2000, None);
            }
            self.icon_timer = true;
            self.icon_retries = 0;
        }
    }

    fn stop_icon_retry(&mut self) {
        if self.icon_timer {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_ICON);
            }
            self.icon_timer = false;
        }
    }

    fn on_icon_timer(&mut self) {
        self.icon_retries += 1;
        if self.icon_retries > ICON_RETRIES {
            self.stop_icon_retry();
            util::log(&self.paths.log, "tray icon could not be added (notification area not ready); a later Explorer restart adds it");
            return;
        }
        self.add_icon();
    }

    fn remove_icon(&mut self) {
        let nid = self.nid();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            if !self.icon.is_invalid() {
                let _ = DestroyIcon(self.icon);
            }
        }
        self.icon = HICON::default();
        self.icon_kind = None;
    }

    /// Updates icon + tooltip if they changed. Called by the timer (2x/s at most) and on engine events.
    fn refresh(&mut self) {
        if self.exiting {
            return;
        }
        let (kind, tip) = self.current_view();
        if !self.icon_added {
            self.tip = tip; // the retry timer adds the icon with the current view
            return;
        }
        if Some(kind) == self.icon_kind && tip == self.tip {
            return;
        }
        let mut nid = self.nid();
        nid.uFlags = NIF_TIP;
        copy_w(&mut nid.szTip, &tip);
        let mut new_icon = None;
        if Some(kind) != self.icon_kind {
            let h = make_icon(kind, self.icon_size);
            nid.hIcon = h;
            nid.uFlags |= NIF_ICON;
            new_icon = Some(h);
        }
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() };
        if let Some(h) = new_icon {
            if !self.icon.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(self.icon);
                }
            }
            self.icon = h;
            self.icon_kind = Some(kind);
        }
        self.tip = tip;
        if !ok {
            // The icon is gone (or Explorer timed out): let the retry timer NIM_ADD it again.
            self.icon_added = false;
            self.arm_icon_retry();
        }
    }

    fn balloon(&self, title: &str, text: &str) {
        let mut nid = self.nid();
        nid.uFlags = NIF_INFO;
        copy_w(&mut nid.szInfoTitle, title);
        copy_w(&mut nid.szInfo, text);
        nid.dwInfoFlags = NIIF_WARNING;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// Pushes the on/pause state to the engine, sets the timer, refreshes the icon.
    fn apply(&mut self) {
        let want = self.ctl.want_run() && !self.suspended && !self.exiting;
        self.sh.want_run.store(want, SeqCst);
        self.sh.wake();
        self.update_timer();
        self.refresh();
    }

    /// Timer only while glow is on. Glowing: 2x/s for the icon color. Paused: fires when the pause ends
    /// (re-armed at most every 60 s). Anything else (waiting for the strip, Claude): every 2 s, enough for
    /// GLOW_STOP; icon and tooltip changes arrive with WM_ENGINE. Off = no timer at all.
    fn update_timer(&mut self) {
        let ms = if !self.ctl.on || self.exiting {
            0
        } else if let Some(t) = self.ctl.paused_until {
            (t.saturating_sub(util::unix_now()).max(1) * 1000).min(60_000) as u32
        } else if self.sh.state() == EngineState::Glowing {
            500
        } else {
            2000
        };
        if ms != self.timer_ms {
            unsafe {
                if ms == 0 {
                    let _ = KillTimer(Some(self.hwnd), TIMER_ID);
                } else {
                    SetTimer(Some(self.hwnd), TIMER_ID, ms, None);
                }
            }
            self.timer_ms = ms;
        }
    }

    fn persist(&mut self) {
        if self.settings.glow_on_start != self.ctl.on {
            let on = self.ctl.on;
            self.save_setting(|s| s.glow_on_start = on);
        }
    }

    /// Changes one setting in memory and in the ini, keeping any hand edits made to the file since startup.
    fn save_setting(&mut self, f: impl Fn(&mut Settings)) {
        f(&mut self.settings);
        Settings::save_merged(&self.paths.ini, &self.settings, f);
    }

    /// GLOW_STOP (a file another program can create to ask glow to stop; legacy, the MCP server now uses
    /// `--glow off`) is for us unless another live glow process owns GLOW_ACTIVE.
    fn stop_file_is_ours(&self) -> bool {
        let pid = util::read_pid(&self.paths.active);
        if pid == 0 || pid == std::process::id() {
            return true;
        }
        if util::glow_owner_alive(pid) {
            return false;
        }
        // Leftover GLOW_ACTIVE (crash / forced shutdown), its pid possibly reused by an unrelated program:
        // remove it so status-hook.js, whose pid check cannot tell, drives the strip again.
        if util::read_pid(&self.paths.active) == pid {
            util::try_delete(&self.paths.active);
        }
        true
    }

    fn turned_on(&mut self) {
        self.balloon_shown = false;
        if self.paths.stop.exists() && self.stop_file_is_ours() {
            util::try_delete(&self.paths.stop); // stale request from before
        }
    }

    fn set_glow(&mut self, on: bool, why: &str) {
        let was = self.ctl;
        self.ctl.set(on);
        if on && !was.on {
            self.turned_on();
        }
        if on && was.want_run() {
            self.sh.kick.store(true, SeqCst); // already on: retry a waiting engine now
        }
        if was != self.ctl {
            util::log(&self.paths.log, &format!("glow {} ({why})", if on { "on" } else { "off" }));
        }
        self.persist();
        self.apply();
    }

    fn toggle(&mut self, why: &str) {
        let was = self.ctl;
        self.ctl.toggle();
        if self.ctl.on && !was.on {
            self.turned_on();
        }
        let what = if was.paused() {
            "resumed"
        } else if self.ctl.on {
            "glow on"
        } else {
            "glow off"
        };
        util::log(&self.paths.log, &format!("{what} ({why})"));
        self.persist();
        self.apply();
    }

    fn pause(&mut self, minutes: u64) {
        if self.ctl.pause(util::unix_now(), minutes) {
            util::log(&self.paths.log, &format!("paused for {minutes} min (until {})", self.until_hhmm()));
            self.apply();
        }
    }

    fn resume(&mut self, why: &str) {
        if self.ctl.paused() {
            self.ctl.resume();
            util::log(&self.paths.log, &format!("resumed ({why})"));
            self.apply();
        }
    }

    fn on_timer(&mut self) {
        if self.ctl.tick(util::unix_now()) {
            util::log(&self.paths.log, "pause ended, resuming");
            self.balloon_shown = false;
            self.apply();
        }
        if self.ctl.on && self.paths.stop.exists() && self.stop_file_is_ours() {
            util::try_delete(&self.paths.stop);
            self.set_glow(false, "GLOW_STOP");
            return;
        }
        self.refresh();
        self.update_timer(); // a pause timer is re-armed with the time left
    }

    fn on_engine(&mut self, state: EngineState) {
        self.refresh();
        self.update_timer();
        if state == EngineState::Firewall && !self.balloon_shown && self.ctl.want_run() {
            self.balloon_shown = true;
            self.balloon(
                "Yeelight glow",
                "The strip could not connect back to this PC. Windows Firewall may be blocking yeelight-tray.exe (allow it on Private networks). Retrying every minute.",
            );
        }
    }

    fn suspend(&mut self, on: bool) {
        if self.suspended == on {
            if !on {
                // The engine may have been stopped without the App (borrowed at PBT_APMSUSPEND): undo that.
                self.sh.quiet_stop.store(false, SeqCst);
                self.apply();
            }
            return;
        }
        self.suspended = on;
        if on {
            self.sh.quiet_stop.store(true, SeqCst); // nobody may stop a handed-back flow while the PC sleeps
            self.apply();
            self.sh.wait_idle(3000); // restore the strip before the PC sleeps
        } else {
            self.sh.quiet_stop.store(false, SeqCst);
            self.ctl.tick(util::unix_now());
            self.apply();
        }
    }

    /// Exit / sign-out / shutdown: stop the engine and wait (bounded) for it to restore the strip.
    fn shutdown(&mut self, why: &str) {
        if self.exiting {
            return;
        }
        self.exiting = true;
        util::log(&self.paths.log, &format!("tray exit ({why})"));
        if why != "menu" {
            self.sh.quiet_stop.store(true, SeqCst); // sign-out / WM_CLOSE: no endless flow left behind
        }
        self.sh.want_run.store(false, SeqCst);
        self.sh.exit.store(true, SeqCst);
        self.sh.wake();
        self.sh.wait_done(4500);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_ID);
        }
        self.timer_ms = 0;
        self.stop_icon_retry();
        self.remove_icon();
    }

    /// Explorer restarted: the icon is gone, put it back.
    fn on_taskbar_created(&mut self) {
        self.icon_added = false;
        self.add_icon();
    }

    fn claude_enabled(&self) -> bool {
        !self.paths.disabled.exists()
    }

    fn command(&mut self, c: usize) -> isize {
        match c {
            CMD_ON => self.set_glow(true, "command"),
            CMD_OFF => self.set_glow(false, "command"),
            CMD_TOGGLE => self.toggle("command"),
            CMD_STATUS => {}
            _ => return 0,
        }
        ctl::encode_status(&self.ctl, util::unix_now(), self.sh.state(), self.claude_enabled())
    }

    fn build_menu(&self) -> Option<HMENU> {
        unsafe {
            let add = |menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
                let t = wide(text);
                let _ = AppendMenuW(menu, flags, id, PCWSTR(t.as_ptr()));
            };
            let check = |b: bool| if b { MF_CHECKED } else { MF_UNCHECKED };
            let m = CreatePopupMenu().ok()?;
            add(m, MF_STRING | MF_GRAYED, ID_INFO, &self.tip);
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
            add(m, MF_STRING | check(self.ctl.on), ID_GLOW, "Screen glow");
            if self.ctl.paused() {
                add(m, MF_STRING, ID_RESUME, &ctl::resume_label(&self.until_hhmm()));
            } else {
                let en = if self.ctl.on { MF_ENABLED } else { MF_GRAYED };
                add(m, MF_STRING | en, ID_PAUSE30, "Pause 30 minutes");
                add(m, MF_STRING | en, ID_PAUSE60, "Pause 1 hour");
            }
            if let Ok(sub) = CreatePopupMenu() {
                for (i, mode) in Mode::ALL.iter().enumerate() {
                    add(sub, MF_STRING, ID_MODE0 + i, mode.label());
                }
                let sel = ID_MODE0 + self.settings.mode.index();
                let _ = CheckMenuRadioItem(sub, ID_MODE0 as u32, (ID_MODE0 + Mode::ALL.len() - 1) as u32, sel as u32, MF_BYCOMMAND.0);
                let _ = AppendMenuW(m, MF_STRING | MF_POPUP, sub.0 as usize, w!("Intensity"));
            }
            if let Ok(sub) = CreatePopupMenu() {
                let preset_pop = self.settings.mode.preset().pop;
                add(sub, MF_STRING, ID_POP0, &format!("Off ({})", util::POP_OFF));
                add(sub, MF_STRING, ID_POP0 + 1, &format!("Normal ({preset_pop}, from Intensity)"));
                add(sub, MF_STRING, ID_POP0 + 2, &format!("Strong ({})", util::POP_STRONG));
                if let Some(i) = ctl::pop_index(self.settings.pop) {
                    let _ = CheckMenuRadioItem(sub, ID_POP0 as u32, (ID_POP0 + 2) as u32, (ID_POP0 + i) as u32, MF_BYCOMMAND.0);
                }
                let _ = AppendMenuW(m, MF_STRING | MF_POPUP, sub.0 as usize, w!("Pop"));
            }
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
            add(m, MF_STRING | check(self.claude_enabled()), ID_CLAUDE, "Claude status on strip");
            add(m, MF_STRING | check(autostart_enabled()), ID_AUTOSTART, "Start with Windows");
            add(m, MF_STRING | check(self.settings.always_glow_on_start), ID_ALWAYS_GLOW, "Always start with glow on");
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
            add(m, MF_STRING, ID_EXIT, "Exit");
            Some(m)
        }
    }

    fn menu_command(&mut self, id: usize) {
        match id {
            ID_GLOW => self.set_glow(!self.ctl.on, "menu"),
            ID_PAUSE30 => self.pause(30),
            ID_PAUSE60 => self.pause(60),
            ID_RESUME => self.resume("menu"),
            i if (ID_POP0..=ID_POP0 + 2).contains(&i) => {
                let p = [Some(util::POP_OFF), None, Some(util::POP_STRONG)][i - ID_POP0];
                self.save_setting(|s| s.pop = p);
                self.sh.set_pop(p);
            }
            i if (ID_MODE0..ID_MODE0 + Mode::ALL.len()).contains(&i) => {
                let mode = Mode::from_index(i - ID_MODE0);
                if mode != self.settings.mode {
                    self.save_setting(|s| s.mode = mode);
                    self.sh.set_mode(mode);
                    util::log(&self.paths.log, &format!("intensity {}", mode.name()));
                }
            }
            ID_CLAUDE => {
                // status-hook.js honors DISABLED; the engine stops drawing Claude's status within ~1s.
                if self.claude_enabled() {
                    let _ = fs::write(&self.paths.disabled, "");
                } else {
                    util::try_delete(&self.paths.disabled);
                }
            }
            ID_AUTOSTART => set_autostart(!autostart_enabled()),
            ID_ALWAYS_GLOW => {
                let on = !self.settings.always_glow_on_start;
                self.save_setting(|s| s.always_glow_on_start = on);
            }
            ID_EXIT => {
                self.shutdown("menu");
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }
    }
}

fn show_menu(hwnd: HWND) {
    let Some(Some(menu)) = with_app(|a| {
        a.refresh();
        a.build_menu()
    }) else {
        return;
    };
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if cmd.0 != 0 {
            with_app(|a| a.menu_command(cmd.0 as usize));
        }
    }
}

/// A sent message (WM_ENDSESSION, WM_CLOSE, PBT_APMSUSPEND) arrived while the App was borrowed: it was
/// dispatched from inside a Shell_NotifyIconW call. Stop the engine without the App, so the strip is still
/// restored. `exit`: for good (wait for the thread), else until the App catches up (wait for the restore).
fn stop_engine_direct(exit: bool) {
    if let Some(sh) = SHARED.get() {
        sh.quiet_stop.store(true, SeqCst);
        sh.want_run.store(false, SeqCst);
        if exit {
            sh.exit.store(true, SeqCst);
        }
        sh.wake();
        if exit {
            sh.wait_done(4500);
        } else {
            sh.wait_idle(3000);
        }
    }
}

/// Queues work for when the App is free again (posted messages never run inside Shell_NotifyIconW).
fn redo_later(hwnd: HWND, what: usize, lp: LPARAM) {
    if lp.0 == 0 {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_REDO, WPARAM(what), LPARAM(1));
        }
    }
}

/// Session end / WM_CLOSE: restore the strip, then end the message loop.
fn quit(why: &str) {
    if with_app(|a| a.shutdown(why)).is_none() {
        stop_engine_direct(true);
    }
    unsafe { PostQuitMessage(0) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_TRAY {
            match lp.0 as u32 & 0xFFFF {
                WM_LBUTTONUP => {
                    // A double click is DOWN, UP, DBLCLK, UP: only the first UP toggles.
                    let dbl = DBLCLK_TICK.swap(0, SeqCst);
                    if dbl == 0 || GetTickCount().wrapping_sub(dbl) > 1000 {
                        with_app(|a| a.toggle("click"));
                    }
                }
                WM_LBUTTONDBLCLK => DBLCLK_TICK.store(GetTickCount().max(1), SeqCst),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        let cm = CMD_MSG.load(SeqCst);
        if cm != 0 && msg == cm {
            return LRESULT(with_app(|a| a.command(wp.0)).unwrap_or(0));
        }
        match msg {
            WM_TIMER if wp.0 == TIMER_ID => {
                with_app(App::on_timer);
                return LRESULT(0);
            }
            WM_TIMER if wp.0 == TIMER_ICON => {
                with_app(App::on_icon_timer);
                return LRESULT(0);
            }
            WM_ENGINE => {
                with_app(|a| a.on_engine(EngineState::from_u8(wp.0 as u8)));
                return LRESULT(0);
            }
            WM_REDO => {
                let done = with_app(|a| match wp.0 {
                    REDO_ICON => a.on_taskbar_created(),
                    REDO_SUSPEND => {
                        if SUSPEND_QUEUED.swap(false, SeqCst) {
                            a.suspend(true)
                        }
                    }
                    REDO_RESUME => a.suspend(false),
                    _ => {}
                });
                if done.is_none() {
                    redo_later(hwnd, wp.0, lp); // only once
                }
                return LRESULT(0);
            }
            WM_QUERYENDSESSION => return LRESULT(1),
            WM_ENDSESSION => {
                if wp.0 != 0 {
                    quit("session end");
                }
                return LRESULT(0);
            }
            // taskkill without /f, Restart Manager, installers: never let DefWindowProc destroy the window
            // (the process would live on with no window, still glowing).
            WM_CLOSE => {
                quit("WM_CLOSE");
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            WM_POWERBROADCAST => {
                match wp.0 {
                    PBT_SUSPEND => {
                        if with_app(|a| a.suspend(true)).is_none() {
                            stop_engine_direct(false); // restore now, before the PC sleeps
                            SUSPEND_QUEUED.store(true, SeqCst);
                            redo_later(hwnd, REDO_SUSPEND, LPARAM(0));
                        }
                    }
                    PBT_RESUMESUSPEND | PBT_RESUMEAUTOMATIC => {
                        SUSPEND_QUEUED.store(false, SeqCst); // a suspend still queued is out of date
                        let done = with_app(|a| a.suspend(false));
                        if done.is_none() {
                            redo_later(hwnd, REDO_RESUME, LPARAM(0));
                        }
                    }
                    _ => {}
                }
                return LRESULT(1);
            }
            _ => {}
        }
        let tc = TASKBAR_CREATED.load(SeqCst);
        if tc != 0 && msg == tc {
            // Explorer restarted: put the icon back.
            if with_app(App::on_taskbar_created).is_none() {
                redo_later(hwnd, REDO_ICON, LPARAM(0));
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// Runs the tray until Exit. The caller holds the single-instance mutex.
pub fn run(paths: Paths, force_on: Option<bool>) -> i32 {
    unsafe {
        // Never stay attached to a terminal: closing it would kill the tray without restoring the strip.
        let _ = windows::Win32::System::Console::FreeConsole();
        let Ok(module) = GetModuleHandleW(None) else { return 1 };
        let hinst: HINSTANCE = module.into();
        cmd_msg();
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), SeqCst);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // A real (never shown) top-level window: FindWindow, TaskbarCreated and WM_ENDSESSION reach it.
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOOLWINDOW, CLASS, w!("Yeelight tray"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None)
        else {
            return 1;
        };

        let mut settings = Settings::load(&paths.ini);
        let on = force_on.unwrap_or(settings.starts_glowing());
        if on != settings.glow_on_start {
            settings.glow_on_start = on;
            settings.save(&paths.ini); // keeps strip_host and any other line it does not own
        }
        let sh = Arc::new(Shared::new(&settings));
        sh.hwnd.store(hwnd.0 as isize, SeqCst);
        let _ = SHARED.set(sh.clone());
        // A GLOW_ACTIVE left by a crash whose pid now belongs to an unrelated program would make
        // status-hook.js and the MCP server think a glow still runs: remove it (a live glow process is kept).
        let stale = util::read_pid(&paths.active);
        if stale != 0 && stale != std::process::id() && !util::glow_owner_alive(stale) && util::read_pid(&paths.active) == stale {
            util::try_delete(&paths.active);
            util::log(&paths.log, &format!("removed a stale GLOW_ACTIVE (pid {stale} is not a glow process)"));
        }
        if let Err(e) = engine::spawn(sh.clone(), paths.clone()) {
            util::log(&paths.log, &format!("cannot start the glow thread: {e}"));
            return 1;
        }
        util::log(&paths.log, &format!("tray start pid={} glow={}", std::process::id(), if on { "on" } else { "off" }));
        let icon_size = GetSystemMetrics(SM_CXSMICON).clamp(16, 64);
        let app = App {
            hwnd,
            sh,
            paths,
            settings,
            ctl: GlowCtl { on, paused_until: None },
            suspended: false,
            exiting: false,
            icon: HICON::default(),
            icon_kind: None,
            icon_size,
            tip: String::new(),
            balloon_shown: false,
            timer_ms: 0,
            icon_added: false,
            icon_timer: false,
            icon_retries: 0,
        };
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|a| {
            a.add_icon();
            if a.ctl.on {
                a.turned_on();
            }
            a.apply();
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // WM_QUIT without Exit (should not happen): still restore the strip.
        with_app(|a| a.shutdown("quit"));
        0
    }
}
