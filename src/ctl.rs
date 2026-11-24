//! Pure tray logic (no Win32): glow on/off + pause state, tooltip and menu texts, icon choice and the
//! status word the running instance hands to `--status` / `--glow`. Kept pure so `--selftest` covers it.

use crate::engine::EngineState;

/// glow on/off (the user's choice, persisted) and a pause (never persisted).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlowCtl {
    pub on: bool,
    /// Wall clock (unix seconds) at which a pause ends.
    pub paused_until: Option<u64>,
}

impl GlowCtl {
    /// Explicit on / off (menu, CLI). Clears any pause.
    pub fn set(&mut self, on: bool) {
        self.on = on;
        self.paused_until = None;
    }

    /// Left click / `--glow toggle`: paused -> resume now; otherwise flip on/off.
    pub fn toggle(&mut self) {
        if self.paused_until.is_some() {
            self.paused_until = None;
        } else {
            self.on = !self.on;
        }
    }

    /// Pause for `minutes` from `now`. Ignored while glow is off. Returns true if it paused.
    pub fn pause(&mut self, now: u64, minutes: u64) -> bool {
        if !self.on {
            return false;
        }
        self.paused_until = Some(now + minutes * 60);
        true
    }

    pub fn resume(&mut self) {
        self.paused_until = None;
    }

    /// Ends an expired pause. Returns true if it just resumed.
    pub fn tick(&mut self, now: u64) -> bool {
        match self.paused_until {
            Some(t) if now >= t => {
                self.paused_until = None;
                true
            }
            _ => false,
        }
    }

    pub fn paused(&self) -> bool {
        self.paused_until.is_some()
    }

    /// The engine may own the strip.
    pub fn want_run(&self) -> bool {
        self.on && self.paused_until.is_none()
    }
}

/// Tray tooltip. `until_hhmm`: local time the pause ends.
pub fn tooltip(ctl: &GlowCtl, until_hhmm: &str, state: EngineState) -> String {
    let what = if !ctl.on {
        "off".to_string()
    } else if ctl.paused() {
        format!("paused until {until_hhmm}")
    } else {
        match state {
            EngineState::Claude => "Claude working".into(),
            EngineState::StripOff => "strip off - waiting".into(),
            EngineState::Busy => "strip busy (another program) - waiting".into(),
            EngineState::Unreachable => "strip unreachable - retrying".into(),
            EngineState::NoStrip => "no strip found - retrying".into(),
            EngineState::Firewall => "strip can't connect back (firewall?) - retrying".into(),
            EngineState::Retrying => "connection lost - retrying".into(),
            EngineState::Connecting | EngineState::Idle => "on (connecting)".into(),
            EngineState::Glowing => "on".into(),
        }
    };
    format!("Yeelight glow: {what}")
}

pub fn resume_label(until_hhmm: &str) -> String {
    format!("Resume now (paused until {until_hhmm})")
}

/// What the tray icon shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    /// Glow off: solid gray dot.
    Off,
    /// Paused: dim dot with a pause mark.
    Paused,
    /// On but not driving the strip yet (connecting, strip off, retrying): gray ring.
    Waiting,
    /// Glowing (current color) or Claude status (orange).
    Color(u32),
}

pub const CLAUDE_ORANGE: u32 = 0xFFA828;

pub fn icon_kind(ctl: &GlowCtl, state: EngineState, rgb: u32) -> IconKind {
    if !ctl.on {
        IconKind::Off
    } else if ctl.paused() {
        IconKind::Paused
    } else {
        match state {
            EngineState::Glowing if rgb != 0 => IconKind::Color(rgb),
            EngineState::Claude => IconKind::Color(CLAUDE_ORANGE),
            _ => IconKind::Waiting,
        }
    }
}

/// Status word returned by the running instance (fits a 32-bit LRESULT):
/// bit0 valid, bit1 on, bit2 paused, bit3 Claude status enabled, bits 4..7 engine state,
/// bits 8..30 seconds left in the pause.
pub fn encode_status(ctl: &GlowCtl, now: u64, state: EngineState, claude_enabled: bool) -> isize {
    let left = ctl.paused_until.map(|t| t.saturating_sub(now).min(0x7F_FFFF)).unwrap_or(0) as isize;
    1 | (isize::from(ctl.on) << 1) | (isize::from(ctl.paused()) << 2) | (isize::from(claude_enabled) << 3) | ((state as isize & 15) << 4) | (left << 8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub on: bool,
    pub paused: bool,
    pub claude_enabled: bool,
    pub state: EngineState,
    pub pause_left_secs: u64,
}

pub fn decode_status(v: isize) -> Option<Status> {
    if v & 1 == 0 {
        return None;
    }
    Some(Status {
        on: v & 2 != 0,
        paused: v & 4 != 0,
        claude_enabled: v & 8 != 0,
        state: EngineState::from_u8(((v >> 4) & 15) as u8),
        pause_left_secs: ((v >> 8) & 0x7F_FFFF) as u64,
    })
}

fn json_str(s: Option<&str>) -> String {
    match s {
        Some(v) => format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")),
        None => "null".into(),
    }
}

/// `--status` JSON. `st` None = no instance running.
pub fn status_json(st: Option<&Status>, pid: u32, until_hhmm: Option<&str>) -> String {
    match st {
        None => "{\"running\":false,\"glow\":false,\"paused_until\":null,\"claude\":false}".into(),
        Some(s) => format!(
            "{{\"running\":true,\"pid\":{},\"glow\":{},\"paused\":{},\"paused_until\":{},\"state\":\"{}\",\"claude\":{},\"claude_status_enabled\":{}}}",
            pid,
            s.on,
            s.paused,
            json_str(if s.paused { until_hhmm } else { None }),
            if !s.on {
                "off"
            } else if s.paused {
                "paused"
            } else {
                s.state.name()
            },
            s.on && !s.paused && s.state == EngineState::Claude,
            s.claude_enabled
        ),
    }
}

/// The Pop menu choice for a pop setting: 0 Off (1.0), 1 Normal (None = the preset's pop), 2 Strong (2.3).
/// Any other override (a hand-edited pop) matches no item: None, nothing is checked.
pub fn pop_index(pop: Option<f64>) -> Option<usize> {
    match pop {
        None => Some(1),
        Some(v) if (v - crate::util::POP_OFF).abs() < 1e-6 => Some(0),
        Some(v) if (v - crate::util::POP_STRONG).abs() < 1e-6 => Some(2),
        Some(_) => None,
    }
}
