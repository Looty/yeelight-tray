# yeelight-tray

A Windows tray app that turns a Yeelight Wi-Fi light strip into screen ambient light: the strip follows the colors at the edges of your screen, like the ambient light kits sold for TVs.

- It talks to the strip directly over the Yeelight LAN protocol. No cloud, no account, no hub.
- It uses Yeelight music mode, where the strip connects back to the PC and accepts commands without the usual rate limit, so it can follow the screen at up to 60 frames per second (30 by default).
- It captures the screen with GDI and does all color math on the CPU. No GPU, no driver, no screen-capture permissions.
- When glow stops, the strip goes back to the color and brightness it had before.

## Requirements

- Windows 10 or 11.
- A **Yeelight** Wi-Fi light strip. It speaks the Yeelight LAN protocol, so other brands (Hue, LIFX, Govee and so on) don't work. Tested only with the Yeelight Lightstrip Plus (model `stripe`). Other Yeelight Wi-Fi color lights with music mode may work but are untested.
- **LAN Control turned on** for the strip. Yeelight lights ignore local commands until it is on: in the Yeelight app, tap the strip, open its settings (gear or top-right menu), tap **LAN Control** and turn it on. This doesn't change the strip's settings or app schedules.
- The PC and the strip on the same local network.
- Rust 1.82 or newer to build it.

## Build

```
cargo build --release
```

The exe is `target\release\yeelight-tray.exe` (or under your `CARGO_TARGET_DIR`, if you set one). Copy it to any folder you can write to: the settings, log and marker files live next to the exe.

**Firewall:** in music mode the strip opens a TCP connection back to the PC, and discovery listens for UDP replies. Windows Firewall must allow `yeelight-tray.exe` on Private networks. Windows asks the first time glow starts; if you dismissed that prompt, add the rule in Windows Defender Firewall > Allow an app. If the strip never connects back, the tray shows a balloon saying so and retries every minute.

## Finding the strip

There is no built-in address. The tray looks for the strip in this order:

1. `strip_host` in `yeelight-tray.ini`, for example `strip_host=192.168.1.50`. It must be an IPv4 address (host names are not resolved). When it is set, it is always used: an invalid value is reported as an error, and the tray never falls back to another light.
2. `"strip"` in `ip-cache.json` next to the exe (`{"strip":"192.168.1.50","bulb":"192.168.1.51"}`). The scripts in [yeelight-claude](https://github.com/Looty/yeelight-claude) write this file; the tray only reads it.
3. SSDP discovery: the Yeelight LAN search (`M-SEARCH`, `ST: wifi_bulb`, to `239.255.255.250:1982`), sent twice and listened to for about 2.5 seconds. The first light whose model contains `strip` wins. If no strip answers but exactly one light does, that light is used.

Set `strip_host` if you have more than one strip, several Yeelight lights of which none reports a strip model, or a PC with several network adapters (Hyper-V, WSL, VPN), where the search can go out the wrong one.

The address found is kept until the strip cannot be reached; then it is looked up again on the next retry (every 30 seconds). If a cached address just failed, discovery runs instead; if discovery finds nothing, the tray keeps retrying the cached address. If nothing is found at all, the tooltip says "no strip found - retrying". Changes to `strip_host` or `ip-cache.json` take effect on the next lookup (after a failure, on a "no strip found" retry, or after a restart).

## Tray icon

The icon shows the current glow color. A gray dot means glow is off, a gray ring means glow is on but waiting (connecting, strip off, strip unreachable), a dark dot with a pause mark means paused, and orange means it is showing Claude's status (see below). The tooltip says what it is doing.

- **Left click:** glow on or off. While paused, left click resumes.
- **Right click** opens the menu:
  - **Screen glow:** on or off. The tray remembers this across restarts, unless **Always start with glow on** is checked.
  - **Pause 30 minutes / Pause 1 hour**, or **Resume now** while paused. Pausing puts the strip back as Off does, and glow comes back by itself at the time shown.
  - **Intensity:** Subtle, Moderate (default), High, Intense. Each preset sets how quickly the strip follows the screen, how saturated and bright it is, whether scene cuts snap or glide, and how small a change is ignored.
  - **Pop** (extra saturation): Off (1), Normal (the Intensity preset's own value), Strong (2.3). A different `pop` set by hand in the ini leaves no item checked.
  - **Claude status on strip:** see [Works with yeelight-claude](#works-with-yeelight-claude). Unchecking it creates a `DISABLED` file next to the exe.
  - **Start with Windows:** adds or removes a `YeelightTray` value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
  - **Always start with glow on:** the tray starts with glow on even if you had turned it off before the restart. Off by default. Check **Start with Windows** too to get glow at every sign-in.
  - **Exit:** puts the strip back and quits.

Behaviour worth knowing:

- It never turns the strip on. If the strip is off, glow waits and retries every 30 seconds.
- It does not take over a strip that is already in music mode with another program.
- It never changes the strip's power, default state, name or schedules. Off, pause, exit, sleep, sign-out and shutdown all close music mode and restore the saved color and brightness. If that restore fails (the strip dropped off the network), it is retried on the next connection.
- Only one instance runs; starting it again does nothing.

## Command line

```
yeelight-tray.exe                          start the tray
yeelight-tray.exe --glow on|off|toggle     control the running tray; "on" starts the tray if it is not running
yeelight-tray.exe --status                 print the state as JSON
yeelight-tray.exe --selftest               offline checks and a capture benchmark; exit code 0 = all passed
```

`--status` prints, for example:

```json
{"running":true,"pid":1234,"glow":true,"paused":false,"paused_until":null,"state":"glowing","claude":false,"claude_status_enabled":true}
```

`state` is one of `off`, `paused`, `idle`, `connecting`, `glowing`, `claude`, `strip_off`, `strip_busy`, `unreachable`, `no_strip`, `firewall`, `retrying`. With no tray running it prints `{"running":false,"glow":false,"paused_until":null,"claude":false}`.

`--selftest` uses no network and does not touch the files next to the exe. Its benchmark output includes your screen size, the color on your screen at that moment, your CPU core count and the test's own memory use, so look before pasting it into a public issue.

## Settings: `yeelight-tray.ini`

Plain `key=value` lines next to the exe; `#` and `;` start a comment. The tray creates the file and writes the keys it owns when you change something in the menu. It keeps every other line (comments, `strip_host`, unknown keys) and any hand edits. All keys are read at startup, so restart the tray after editing them by hand.

| Key | Values | Default | Set by |
| --- | --- | --- | --- |
| `glow_on_start` | `0` or `1` | `0` | Screen glow (its last state) |
| `always_glow_on_start` | `0` or `1` | `0` | Always start with glow on |
| `mode` | `subtle`, `moderate`, `high`, `intense` | `moderate` | Intensity |
| `pop` | `default` or `1` to `3` | `default` (the preset's value) | Pop |
| `gamma` | `default` or `0.3` to `3` | `default` (1.2 to 1.7 by preset) | hand |
| `wb` | `r,g,b`, each `0.05` to `4` | `1,1,1` | hand |
| `bright_max` | `1` to `100` | `100` | hand |
| `fps` | `5` to `60` | `30` | hand |
| `strip_host` | an IPv4 address | not set | hand only; the tray never writes it |

- `pop`: saturation boost. `pop=1.7` is read as `default`, for compatibility with older files.
- `gamma`: the brightness curve. Lower is brighter.
- `wb`: white-balance gains in linear light. Lower a channel if white looks tinted.
- `bright_max`: the strip brightness for a full-white screen edge.

A new file looks like this:

```ini
glow_on_start=0
always_glow_on_start=0
mode=moderate
pop=default
gamma=default
wb=1,1,1
bright_max=100
fps=30
```

## Log

`yeelight-tray.log` next to the exe: one line per event (start, glow on/off, strip address and where it came from, music mode, restore, errors) plus a stats line every minute while glowing (fps, capture time, sends per second, color, brightness, how many cells are left out as static and where the color came from). Over 64 KB it is renamed to `yeelight-tray.log.1` and a new file is started.

## How the color is picked

Each frame, the primary screen is scaled down to 128x72 pixels and only a ring along its edges is used.

- Black letterbox or pillarbox bars are cropped out. A new border is adopted after 50 identical frames (about 1.7 s at 30 fps), so a dark scene does not count as bars.
- Areas that stay the same while the rest of the screen changes are left out: a game HUD, the taskbar, browser toolbars, a channel logo, the black margin around a window. A cell is left out once it has sat unchanged through two screen changes (at least a quarter of the screen different, two frames in a row), and comes back after it has changed in two. On a screen that doesn't change, nothing is left out. If almost nothing is left of the ring, the color comes from all changing areas; if even those are too few, from the whole ring as before.
- The color is the dominant hue: the pixels in the strongest 45-degree hue window (plus the neutral pixels), averaged in linear light. Two different colors on screen give one of them, not a mix of both.
- Brightness is the brightest channel of the whole ring's average, so a pure blue screen gives full brightness.
- Dark scenes hold the last hue at the lowest brightness instead of flickering between hues.
- Changes are smoothed with a spring, and the strip gets fine steps every frame while it moves. On High and Intense, scene cuts snap to the new color with a short fade; on Subtle and Moderate they glide like any other change. (This and the Subtle / Moderate stickiness, 0.6 / 0.7, differ from the design doc; so does the cut detector, which compares the ring's mean color instead of the picked one.)

[docs/ambient-algorithm.md](docs/ambient-algorithm.md) has the full design, the presets and the projects it borrows from. The code is in `src/color.rs`.

## Resource use

About 1% of total CPU at 30 fps on a modern desktop PC, almost all of it the GDI screen capture. Private memory is about 1 MB. While glowing the working set is larger, because GDI maps the screen readback into the process; the tray trims it again when glow is off or paused. With glow off the tray is idle.

## Limits

- Only the primary monitor is captured.
- HDR, exclusive-fullscreen games and copy-protected video may capture as black. The lock screen and UAC prompts are not captured.
- One strip at a time, IPv4 only.

## Works with yeelight-claude

[yeelight-claude](https://github.com/Looty/yeelight-claude) shows Claude Code's working and finished status on the strip and lets Claude control the lights through an MCP server. Put `yeelight-tray.exe` in the yeelight-claude folder and the two work together through small files in that folder:

- While the tray drives the strip it writes its process id to `GLOW_ACTIVE`. The status hook then writes Claude's status to `CLAUDE_STATUS` instead of talking to the strip, and the tray draws it: a slow orange glide while Claude works, then a green glide back to the screen color when it finishes. While glow is off or paused, the hook drives the strip itself.
- If you turn glow off while Claude is working, the tray hands the orange glide back to the strip, so the hook can end it later.
- **Claude status on strip** in the menu creates or removes `DISABLED`, which both the tray and the hook honor.
- The tray reads the strip address from yeelight-claude's `ip-cache.json`.
- The MCP server's `screen_glow` tool starts and stops the tray (`--glow on|off`, `--status`).

On its own, without yeelight-claude, the tray works the same; nothing writes `CLAUDE_STATUS`, so it never shows Claude's status.

## License

MIT. See [LICENSE](LICENSE).
