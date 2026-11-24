//! yeelight-tray: screen glow for a Yeelight light strip, as a tray app.
//!
//!   yeelight-tray.exe                      start the tray (a second launch exits silently)
//!   yeelight-tray.exe --glow on|off|toggle tell the running tray; "on" starts the tray if none runs
//!   yeelight-tray.exe --status             JSON {running, glow, paused_until, claude, ...}
//!   yeelight-tray.exe --selftest           offline checks + capture benchmark, exit code 0/1
#![windows_subsystem = "windows"]

mod capture;
mod color;
mod ctl;
mod engine;
mod icon;
mod proto;
mod selftest;
mod tray;
mod util;

use std::io::Write as _;
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_ABORTIFHUNG};

use util::Paths;

const MUTEX_NAME: PCWSTR = w!("Local\\YeelightTray");

/// GUI-subsystem exe: print to the caller's pipe if stdout is redirected, else to its console.
fn init_console() {
    unsafe {
        let has_stdout = matches!(GetStdHandle(STD_OUTPUT_HANDLE), Ok(h) if !h.is_invalid() && !h.0.is_null());
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Real pixels for the capture, not a scaled virtual screen.
fn dpi_aware() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn find_window() -> Option<HWND> {
    unsafe { FindWindowW(tray::CLASS, PCWSTR::null()).ok().filter(|h| !h.0.is_null()) }
}

/// Takes the single-instance mutex. False if another instance holds it.
fn take_mutex() -> bool {
    unsafe {
        match CreateMutexW(None, true, MUTEX_NAME) {
            Ok(_) => GetLastError() != ERROR_ALREADY_EXISTS, // the handle stays open for the process lifetime
            Err(_) => false,
        }
    }
}

/// Sends a command to the running tray and prints its status JSON.
fn send_cmd(h: HWND, c: usize) -> i32 {
    let mut res: usize = 0;
    let mut ok = LRESULT(0);
    for _ in 0..3 {
        res = 0;
        ok = unsafe { SendMessageTimeoutW(h, tray::cmd_msg(), WPARAM(c), LPARAM(0), SMTO_ABORTIFHUNG, 3000, Some(&mut res)) };
        // Delivered but answered 0: the tray was busy (re-entrant) and did not run the command; retry.
        // Not delivered (timeout): do not retry, the command may still run.
        if ok.0 == 0 || res != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let st = ctl::decode_status(res as isize);
    if ok.0 == 0 || st.is_none() {
        println!("{{\"running\":true,\"error\":\"the running yeelight-tray did not answer\"}}");
        return 1;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    let until = st.filter(|s| s.paused).map(|s| util::local_hhmm(util::unix_now() + s.pause_left_secs));
    println!("{}", ctl::status_json(st.as_ref(), pid, until.as_deref()));
    0
}

fn cli_glow(c: usize) -> i32 {
    if let Some(h) = find_window() {
        return send_cmd(h, c);
    }
    if !take_mutex() {
        // An instance is starting up: wait for its window.
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            if let Some(h) = find_window() {
                return send_cmd(h, c);
            }
        }
        println!("{{\"running\":true,\"error\":\"yeelight-tray is starting but did not answer\"}}");
        return 1;
    }
    if c == tray::CMD_ON {
        dpi_aware();
        return tray::run(Paths::from_exe(), Some(true)); // we hold the mutex: become the tray, glow on
    }
    println!("{}", ctl::status_json(None, 0, None));
    0
}

fn usage(code: i32) -> i32 {
    println!("yeelight-tray [--glow on|off|toggle] [--status] [--selftest]");
    code
}

fn main() {
    init_console();
    let args: Vec<String> = std::env::args().skip(1).map(|a| a.to_ascii_lowercase()).collect();
    let code = match args.first().map(String::as_str) {
        None => {
            if take_mutex() {
                dpi_aware();
                tray::run(Paths::from_exe(), None)
            } else {
                0 // already running: exit silently
            }
        }
        Some("--selftest") => {
            dpi_aware();
            selftest::run()
        }
        Some("--status") => match find_window() {
            Some(h) => send_cmd(h, tray::CMD_STATUS),
            None => {
                println!("{}", ctl::status_json(None, 0, None));
                0
            }
        },
        Some("--glow") => match args.get(1).map(String::as_str) {
            Some("on") => cli_glow(tray::CMD_ON),
            Some("off") => cli_glow(tray::CMD_OFF),
            Some("toggle") => cli_glow(tray::CMD_TOGGLE),
            _ => usage(1),
        },
        Some("--help" | "-h" | "/?") => usage(0),
        Some(_) => usage(1),
    };
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}
