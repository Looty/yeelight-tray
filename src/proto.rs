//! Yeelight LAN protocol helpers (pure, no IO).
//! Messages are one JSON object per line ending in \r\n, and must stay under 235 bytes.

use std::fmt::Write as _;
use std::net::Ipv4Addr;

pub const PORT: u16 = 55443;
pub const MAX_MSG: usize = 235;

/// SSDP discovery (same search as yeelight.js): multicast group and port, and the search message.
pub const SSDP_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const SSDP_PORT: u16 = 1982;
pub const SSDP_SEARCH: &str = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1982\r\nMAN: \"ssdp:discover\"\r\nST: wifi_bulb\r\n\r\n";

/// power,color_mode,rgb,ct,hue,sat,bright,flowing,music_on
pub const PROPS: [&str; 9] = ["power", "color_mode", "rgb", "ct", "hue", "sat", "bright", "flowing", "music_on"];

/// Claude "working": light orange @75 <-> deeper orange @45, 1.8s each way.
pub const WORKING_FLOW: &str = "1800,1,16753960,75,1800,1,16742400,45";
pub const GREEN_RGB: u32 = 58970; // 0x00E65A

/// Appends `{"id":..,"method":"..","params":[..]}` (no line ending) to `out`.
pub fn write_cmd(out: &mut String, id: u32, method: &str, params: std::fmt::Arguments) {
    let _ = write!(out, "{{\"id\":{id},\"method\":\"{method}\",\"params\":[{params}]}}");
}

pub fn cmd(id: u32, method: &str, params: &str) -> String {
    let mut s = String::with_capacity(64);
    write_cmd(&mut s, id, method, format_args!("{params}"));
    s
}

pub fn get_prop_params() -> String {
    let quoted: Vec<String> = PROPS.iter().map(|p| format!("\"{p}\"")).collect();
    quoted.join(",")
}

/// Integer with optional surrounding whitespace and sign (i32 range), else `dflt`.
pub fn parse_int(s: &str, dflt: i64) -> i64 {
    s.trim().parse::<i32>().map(i64::from).unwrap_or(dflt)
}

/// Restore = color for the saved color_mode, then brightness. Never set_power.
/// p: power,color_mode,rgb,ct,hue,sat,bright,flowing[,music_on]
pub fn restore_cmds(p: &[String], first_id: u32) -> [String; 2] {
    let at = |i: usize| p.get(i).map(String::as_str).unwrap_or("");
    let color = match at(1) {
        "2" => cmd(first_id, "set_ct_abx", &format!("{},\"smooth\",500", parse_int(at(3), 4000))),
        "3" => cmd(first_id, "set_hsv", &format!("{},{},\"smooth\",500", parse_int(at(4), 0), parse_int(at(5), 0))),
        _ => cmd(first_id, "set_rgb", &format!("{},\"smooth\",500", parse_int(at(2), 16777215).max(1))),
    };
    let br = parse_int(at(6), 50).clamp(1, 100);
    [color, cmd(first_id + 1, "set_bright", &format!("{br},\"smooth\",500"))]
}

/// Takes one complete line (\n or \r\n terminated) out of `buf`.
pub fn take_line(buf: &mut Vec<u8>) -> Option<String> {
    let nl = buf.iter().position(|&c| c == b'\n')?;
    let mut end = nl;
    if end > 0 && buf[end - 1] == b'\r' {
        end -= 1;
    }
    let line = String::from_utf8_lossy(&buf[..end]).into_owned();
    buf.drain(..=nl);
    Some(line)
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// True if `line` has `"id": <id>` followed by `,` or `}` (so id 7 never matches id 70).
pub fn is_reply_to(line: &str, id: u32) -> bool {
    let b = line.as_bytes();
    let want = id.to_string();
    let mut from = 0;
    while let Some(pos) = line[from..].find("\"id\"") {
        let start = from + pos + 4;
        from = start;
        let mut i = skip_ws(b, start);
        if i >= b.len() || b[i] != b':' {
            continue;
        }
        i = skip_ws(b, i + 1);
        let d0 = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == d0 || line[d0..i] != want {
            continue;
        }
        i = skip_ws(b, i);
        if i < b.len() && (b[i] == b',' || b[i] == b'}') {
            return true;
        }
    }
    false
}

pub fn is_error(line: &str) -> bool {
    line.contains("\"error\"")
}

/// `"result":[ "a", "b", ... ]` -> the quoted strings.
pub fn parse_result(line: &str) -> Option<Vec<String>> {
    let b = line.as_bytes();
    let mut from = 0;
    while let Some(pos) = line[from..].find("\"result\"") {
        let start = from + pos + 8;
        from = start;
        let mut i = skip_ws(b, start);
        if i >= b.len() || b[i] != b':' {
            continue;
        }
        i = skip_ws(b, i + 1);
        if i >= b.len() || b[i] != b'[' {
            continue;
        }
        let end = line.rfind(']')?;
        if end <= i {
            return None;
        }
        let inner = &line[i + 1..end];
        let mut items = Vec::new();
        let mut rest = inner;
        while let Some(q) = rest.find('"') {
            let after = &rest[q + 1..];
            let Some(q2) = after.find('"') else { break };
            items.push(after[..q2].to_string());
            rest = &after[q2 + 1..];
        }
        return Some(items);
    }
    None
}

/// The first `"key": "value"` string value in a flat JSON text (no escapes inside the value).
pub fn json_str_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let b = json.as_bytes();
    let pat = format!("\"{key}\"");
    let mut from = 0;
    while let Some(pos) = json[from..].find(&pat) {
        let start = from + pos + pat.len();
        from = start;
        let mut i = skip_ws(b, start);
        if i >= b.len() || b[i] != b':' {
            continue;
        }
        i = skip_ws(b, i + 1);
        if i >= b.len() || b[i] != b'"' {
            continue;
        }
        let rest = &json[i + 1..];
        let end = rest.find('"')?;
        return Some(&rest[..end]);
    }
    None
}

/// A dotted IPv4 address ("a.b.c.d", surrounding whitespace ignored). Host names are not resolved.
pub fn parse_ipv4(v: &str) -> Option<Ipv4Addr> {
    let v = v.trim();
    if v.is_empty() || !v.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    v.parse().ok()
}

/// `"strip": "a.b.c.d"` from ip-cache.json, if it is a valid IPv4 address.
pub fn strip_from_cache(json: &str) -> Option<Ipv4Addr> {
    parse_ipv4(json_str_value(json, "strip")?)
}

/// One light that answered the SSDP search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub ip: Ipv4Addr,
    /// The `model:` header, lower case ("stripe" = Lightstrip Plus, "color" = Color Bulb, ...).
    pub model: String,
}

/// An SSDP reply (or NOTIFY): `Location: yeelight://a.b.c.d:55443` and `model:`. Header names are
/// case-insensitive. None if there is no yeelight:// location with an IPv4 address.
pub fn parse_ssdp_reply(text: &str) -> Option<Found> {
    let (mut ip, mut model) = (None, String::new());
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else { continue };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("location") {
            let scheme = "yeelight://";
            if value.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme)) {
                let host = value[scheme.len()..].split([':', '/']).next().unwrap_or("");
                ip = parse_ipv4(host);
            }
        } else if name.eq_ignore_ascii_case("model") {
            model = value.to_ascii_lowercase();
        }
    }
    Some(Found { ip: ip?, model })
}

/// The strip among the lights that answered: the first whose model contains "strip"; else, if exactly
/// one light answered (replies repeat, so counted by address), that one. None if it cannot tell.
pub fn pick_strip(found: &[Found]) -> Option<&Found> {
    if let Some(f) = found.iter().find(|f| f.model.contains("strip")) {
        return Some(f);
    }
    let first = found.first()?;
    found.iter().all(|f| f.ip == first.ip).then_some(first)
}

/// Where the strip's address came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripFrom {
    /// `strip_host` in yeelight-tray.ini.
    Ini,
    /// `"strip"` in ip-cache.json (written by the Node scripts).
    Cache,
    /// SSDP discovery.
    Discovery,
}

impl StripFrom {
    pub fn describe(self) -> &'static str {
        match self {
            StripFrom::Ini => "strip_host in yeelight-tray.ini",
            StripFrom::Cache => "ip-cache.json",
            StripFrom::Discovery => "discovery",
        }
    }
}

/// The configured strip address, before discovery: `strip_host` from the ini text, else `"strip"` from the
/// ip-cache.json text. `skip_cache`: that cached address just failed, leave it out (discovery comes next).
/// A `strip_host` that is set but not an IPv4 address is Err (it is never silently replaced by another light).
pub fn configured_strip(ini_host: Option<&str>, cache_json: Option<&str>, skip_cache: Option<Ipv4Addr>) -> Result<Option<(Ipv4Addr, StripFrom)>, String> {
    if let Some(h) = ini_host.map(str::trim).filter(|h| !h.is_empty()) {
        return match parse_ipv4(h) {
            Some(ip) => Ok(Some((ip, StripFrom::Ini))),
            None => Err(format!("strip_host={h} in yeelight-tray.ini is not an IPv4 address")),
        };
    }
    Ok(cache_json.and_then(strip_from_cache).filter(|ip| Some(*ip) != skip_cache).map(|ip| (ip, StripFrom::Cache)))
}

/// start_cf for Claude "working" (endless, stays at the end state; glow resumes on idle).
pub fn working_params() -> String {
    format!("0,1,\"{WORKING_FLOW}\"")
}

/// start_cf that hands Claude "working" back to status-hook.js after a restore: the hook's own form
/// (action 0 = the strip returns to the restored state when the hook later finishes or stops the flow).
pub fn handback_params() -> String {
    format!("0,0,\"{WORKING_FLOW}\"")
}

/// start_cf for Claude "finished": green glide, hold, glide back to the current glow color.
pub fn finished_params(back_rgb: u32, bright: i32) -> String {
    format!("3,1,\"2500,1,{GREEN_RGB},70,4000,7,0,0,2500,1,{back_rgb},{bright}\"")
}
