//! `--selftest`: color, protocol and tray-logic checks. No network, and nothing in
//! the data dir is touched (the Claude status watcher and the ini writer are tested in a temp dir).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::capture::Capture;
use crate::color::*;
use crate::ctl::{self, GlowCtl, IconKind};
use crate::engine::{ClaudeWatch, EngineState};
use crate::proto::*;
use crate::util::{self, Paths, Settings};

struct T {
    fails: u32,
}

impl T {
    fn check(&mut self, name: &str, ok: bool, detail: impl AsRef<str>) {
        if !ok {
            self.fails += 1;
        }
        let d = detail.as_ref();
        println!("  {} {}{}", if ok { "PASS" } else { "FAIL" }, name, if d.is_empty() { String::new() } else { format!("  ({d})") });
    }
}

fn fill(px: &mut [u32], c: u32) {
    px.iter_mut().for_each(|p| *p = c);
}

/// The engine's brightness send decision fed straight from `smooth()` at 30 fps, with a white target whose
/// brightness is `bright(frame)`. Returns (set_bright sends from frame `from` on, last sent, last output).
fn bright_sends(mode: Mode, frames: usize, from: usize, bright: impl Fn(usize) -> f64) -> (u32, i32, f64) {
    let p = Params::new(mode, None, None, [1.0; 3], 100.0);
    let mut a = Ambient::new();
    let (mut sent, mut n, mut last) = ((-1, -1, -1), 0, 0.0);
    for f in 0..frames {
        let t = Target { c: [1.0; 3], h: 0.0, s: 0.0, bright: bright(f), dark: false, mean: [0.5; 3] };
        let o = a.smooth(&t, 1.0 / 30.0, &p);
        let q = o.quantized();
        let (hsv, bri) = p.preset.sends(&o, q, sent);
        if hsv {
            (sent.0, sent.1) = (q.0, q.1);
        }
        if bri {
            sent.2 = q.2;
            n += u32::from(f >= from);
        }
        last = o.bright;
    }
    (n, sent.2, last)
}

fn cpu_ms() -> f64 {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 10_000.0;
    t(k) + t(u)
}

/// (working set, private working set = Task Manager's "Memory", private commit) in MB.
fn memory_mb() -> (f64, f64, f64) {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pmc.cb);
    }
    let mb = |v: usize| v as f64 / 1048576.0;
    (mb(pmc.WorkingSetSize), mb(pmc.PrivateWorkingSetSize), mb(pmc.PrivateUsage))
}

pub fn run() -> i32 {
    let mut t = T { fails: 0 };
    println!("yeelight-tray selftest (no network, data dir untouched)");
    let params = |mode: Mode| Params::new(mode, None, None, [1.0; 3], 100.0);
    let pm = params(Mode::Moderate);
    let pop_params = |pop: f64| Params::new(Mode::Moderate, Some(pop), None, [1.0; 3], 100.0);
    // Every case starts from a fresh pipeline (border, sticky winner and dark state carry over otherwise).
    let one = |px: &[u32], p: &Params| Ambient::new().analyze(px, p);

    println!("Color (preset moderate unless named):");
    let mut px = vec![0u32; W * H];
    fill(&mut px, 0xFF0000);
    let mut a = Ambient::new();
    let s = a.analyze(&px, &pm);
    t.check("ring = outer 20% (5872 px)", a.ring_px() == 5872, format!("{} of {} px", a.ring_px(), W * H));
    t.check("pure red -> FF0000, bright 100", !s.dark && s.rgb() == 0xFF0000 && (s.bright - 100.0).abs() < 0.01, format!("{:06X} b={:.1}", s.rgb(), s.bright));
    fill(&mut px, 0x808080);
    let s = one(&px, &pm);
    t.check("gray -> white, bright ~35 (V of linear mean ^1.5)", s.rgb() == 0xFFFFFF && (33.0..=38.0).contains(&s.bright), format!("{:06X} b={:.1}", s.rgb(), s.bright));
    fill(&mut px, 0xFFFFFF);
    let s = one(&px, &pm);
    t.check("white -> bright 100", (s.bright - 100.0).abs() < 0.01, format!("b={:.1}", s.bright));
    fill(&mut px, 0x0000FF);
    let s = one(&px, &pm);
    t.check("pure blue -> 0000FF, bright 100 (V, not luma)", s.rgb() == 0x0000FF && (s.bright - 100.0).abs() < 0.01, format!("{:06X} b={:.1}", s.rgb(), s.bright));
    let mut a = Ambient::new();
    fill(&mut px, 0xFF0000);
    a.analyze(&px, &pm);
    fill(&mut px, 0x000000);
    let s = a.analyze(&px, &pm);
    t.check("black -> DARK: keep previous color, bright 1", s.dark && s.rgb() == 0xFF0000 && (s.bright - 1.0).abs() < 0.01, format!("dark={} {:06X} b={:.1}", s.dark, s.rgb(), s.bright));
    t.check("rgb 0 is never sent", to_rgb(0.0, 0.0, 0.0) == 1, to_rgb(0.0, 0.0, 0.0).to_string());
    // dark hysteresis: enter below Ve 0.05, leave above 0.08 (gray 15 = 0.059, 10 = 0.039, 26 = 0.102)
    let mut a = Ambient::new();
    let mut seq = String::new();
    for g in [26u32, 15, 10, 15, 26] {
        fill(&mut px, g * 0x010101);
        seq.push(if a.analyze(&px, &pm).dark { 'D' } else { '-' });
    }
    t.check("dark hysteresis (0.05 / 0.08)", seq == "--DD-", &seq);
    // mostly gray ring with a saturated blue band: saturation weighting makes it clearly blue
    fill(&mut px, 0x606060);
    px[..8 * W].fill(0x0030FF);
    let mixed = one(&px, &pm).rgb();
    t.check("saturated band dominates gray", (mixed & 255) == 255 && ((mixed >> 16) & 255) < 128, format!("{mixed:06X}"));
    fill(&mut px, 0x123456);
    for y in 16..56 {
        px[y * W + 28..y * W + 100].fill(0xFF0000);
    }
    let s = one(&px, &pm);
    t.check("center is ignored (edges only)", ((s.rgb() >> 16) & 255) < 128, format!("{:06X}", s.rgb()));
    // red left half, blue right half: the colour of interest is one of them, never the magenta average
    for y in 0..H {
        px[y * W..y * W + W / 2].fill(0xFF0000);
        px[y * W + W / 2..y * W + W].fill(0x0000FF);
    }
    let s = one(&px, &pm);
    t.check("50/50 red+blue -> red or blue, not magenta", s.rgb() == 0xFF0000 || s.rgb() == 0x0000FF, format!("{:06X}", s.rgb()));
    // hue stickiness: ring rows 0..r red, the rest blue (rows 0..38 = 3040 red px, 0..34 = 2832, 0..24 = 2312 of 5872)
    let split = |px: &mut [u32], rows: usize| {
        fill(px, 0x0000FF);
        px[..rows * W].fill(0xFF0000);
    };
    let mut a = Ambient::new();
    let mut seq = Vec::new();
    for rows in [38, 34, 24] {
        split(&mut px, rows);
        seq.push(a.analyze(&px, &pm).rgb());
    }
    split(&mut px, 34);
    let unstuck = one(&px, &pm).rgb();
    t.check(
        "hue winner is sticky (0.7), switches on a clear majority",
        seq == [0xFF0000, 0xFF0000, 0x0000FF] && unstuck == 0x0000FF,
        format!("{seq:06X?}, fresh 2832/3040 -> {unstuck:06X}"),
    );
    // letterbox: 10 black rows top and bottom are adopted after 50 identical frames, not before
    fill(&mut px, 0xFFFFFF);
    px[..10 * W].fill(0);
    px[(H - 10) * W..].fill(0);
    let mut a = Ambient::new();
    let mut b49 = 0.0;
    for _ in 0..BORDER_FRAMES - 1 {
        b49 = a.analyze(&px, &pm).bright;
    }
    let before = (a.border(), b49);
    let b50 = a.analyze(&px, &pm).bright;
    let after = (a.border(), b50);
    t.check(
        "letterbox adopted after 50 frames, not before",
        before.0 == (0, 0) && before.1 < 80.0 && after.0 == (0, 10) && (after.1 - 100.0).abs() < 0.01,
        format!("49: {:?} b={:.0}; 50: {:?} b={:.0}", before.0, before.1, after.0, after.1),
    );
    // Static-cell filter. Scene A = dull green, B = dull blue on the top 64 rows; a static saturated red bar on
    // the bottom 8 rows (a HUD, taskbar, logo...). Each scene is held for 3 frames (a screen change is confirmed
    // on its 2nd frame).
    let scene = |px: &mut [u32], top: u32| {
        fill(px, top);
        px[(H - 8) * W..].fill(0xFF0000);
    };
    let mut a = Ambient::new();
    scene(&mut px, 0x608060);
    let first = a.analyze(&px, &pm);
    let mut learned = Vec::new();
    for top in [0x606080, 0x608060] {
        for _ in 0..3 {
            scene(&mut px, top);
            a.analyze(&px, &pm);
        }
        learned.push(a.hud().0);
    }
    let s = a.analyze(&px, &pm); // scene A again, bar masked
    t.check(
        "static saturated bar wins at first, is masked after 2 screen changes",
        first.rgb() == 0xFF0000 && learned == [0, 8 * W as u32] && a.hud().1 == Source::Ring && (s.h - 120.0).abs() < 5.0,
        format!("first {:06X}, masked {learned:?}, then {:06X} h={:.0} via {}", first.rgb(), s.rgb(), s.h, a.hud().1.name()),
    );
    // A few masked cells change (cursor over the bar, a bar value ticking): no colour change, mask unchanged.
    for y in H - 4..H {
        px[y * W + 60..y * W + 64].fill(0x0000FF);
    }
    let mut same = true;
    for _ in 0..30 {
        same &= a.analyze(&px, &pm).rgb() == s.rgb();
    }
    t.check("a change inside the masked area flips nothing", same && a.hud().0 == 8 * W as u32, format!("masked {}", a.hud().0));
    // A static screen never masks anything: identical to the unfiltered pipeline.
    let mut a = Ambient::new();
    scene(&mut px, 0x608060);
    let mut s = a.analyze(&px, &pm);
    for _ in 0..100 {
        s = a.analyze(&px, &pm);
    }
    let fresh = one(&px, &pm);
    t.check(
        "static screen: nothing masked, same as unfiltered",
        a.hud().0 == 0 && s.rgb() == fresh.rgb() && s.bright == fresh.bright,
        format!("masked {}, {:06X} vs {:06X}", a.hud().0, s.rgb(), fresh.rgb()),
    );
    // Too few live cells: the plain ring. Three 24-row bands change in turn: the top 4 times (the rest reaches
    // the max score), the middle twice (now masked: top 2, middle 2), then the bottom once (bottom 3): all masked.
    let mut a = Ambient::new();
    fill(&mut px, 0x404040);
    for (band, c) in [(0, 0x00A000), (0, 0xA000A0), (0, 0x00A000), (0, 0xA000A0), (1, 0x00A000), (1, 0xA000A0), (2, 0x00A000)] {
        px[band * 24 * W..(band + 1) * 24 * W].fill(c);
        for _ in 0..3 {
            a.analyze(&px, &pm);
        }
    }
    let s = a.analyze(&px, &pm);
    let fresh = one(&px, &pm);
    t.check(
        "no live cells: falls back to the plain ring",
        a.hud().1 == Source::Plain && s.rgb() == fresh.rgb() && s.bright == fresh.bright,
        format!("via {}, masked {}, {:06X} vs {:06X}", a.hud().1.name(), a.hud().0, s.rgb(), fresh.rgb()),
    );
    // pop: a moderately colorful scene gets more saturated with Strong than with Off
    fill(&mut px, 0xC08060);
    let (s1, s3) = (one(&px, &pop_params(util::POP_OFF)), one(&px, &pop_params(util::POP_STRONG)));
    t.check("pop Strong saturates more than Off", s3.s > s1.s + 0.1, format!("{:.2} -> {:.2}", s1.s, s3.s));
    fill(&mut px, 0x8A8580); // near gray: no invented color
    let (s1, s3) = (one(&px, &pop_params(util::POP_OFF)), one(&px, &pop_params(util::POP_STRONG)));
    t.check("pop leaves near-gray scenes alone", s1.rgb() == s3.rgb(), format!("{:06X} / {:06X}", s1.rgb(), s3.rgb()));
    let pops: Vec<f64> = Mode::ALL.iter().map(|&m| params(m).pop).collect();
    t.check("pop Normal = preset (1.2 / 1.5 / 1.7 / 2.0)", pops == [1.2, 1.5, 1.7, 2.0] && pop_params(2.3).pop == 2.3, format!("{pops:?}"));
    let wb = Params::new(Mode::Moderate, None, Some(1.0), [1.0, 0.5, 1.0], 80.0);
    fill(&mut px, 0xFFFFFF);
    let s = one(&px, &wb);
    t.check("wb trim tints white, bright_max caps", s.rgb() != 0xFFFFFF && s.c[1] < s.c[0] && (s.bright - 80.0).abs() < 0.01, format!("{:06X} b={:.1}", s.rgb(), s.bright));
    t.check("hs_to_rgb red/green/light blue", hs_to_rgb(0.0, 1.0) == 0xFF0000 && hs_to_rgb(120.0, 1.0) == 0x00FF00 && hs_to_rgb(240.0, 0.5) == 0x8080FF, format!("{:06X}", hs_to_rgb(240.0, 0.5)));
    let (h, s) = rgb_to_hs(255.0, 0.0, 255.0);
    t.check("rgb_to_hs magenta", (h - 300.0).abs() < 1e-9 && (s - 1.0).abs() < 1e-9, format!("{h} {s}"));
    t.check("hue distance wraps", hue_dist(355, 5) == 10 && hue_dist(10, 200) == 170, "");
    t.check("rounding (half to even)", clamp255(2.5) == 2 && clamp255(3.5) == 4 && clamp255(-3.0) == 0 && clamp255(300.0) == 255, "");

    println!("Smoothing:");
    // Spring step response per preset, 30 fps (4 substeps) and 10 fps (12 substeps). Doc: t63/t95 frames at 30 fps.
    let doc_frames = [(11, 25), (6, 13), (4, 9), (2, 6)];
    for (mode, (d63, d95)) in Mode::ALL.into_iter().zip(doc_frames) {
        let pr = mode.preset();
        let response = |fps: f64| {
            let (mut x, mut v) = ([0.0f64], [0.0f64]);
            let (mut t63, mut t95, mut peak) = (None, None, 0.0f64);
            for f in 1..=(4.0 * fps) as usize {
                spring(&mut x, &mut v, &[1.0], pr.k, pr.d, 1.0 / fps);
                peak = peak.max(x[0]);
                if x[0] >= 0.632 && t63.is_none() {
                    t63 = Some(f);
                }
                if x[0] >= 0.95 && t95.is_none() {
                    t95 = Some(f);
                }
            }
            (t63.unwrap_or(0), t95.unwrap_or(0), peak, x[0])
        };
        let (t63, t95, peak, end) = response(30.0);
        let (_, _, peak10, end10) = response(10.0);
        let ok = t63.abs_diff(d63) <= 1 && t95.abs_diff(d95) <= 1 && peak <= 1.0 + 1e-6 && end == 1.0 && peak10 <= 1.0 + 1e-6 && (end10 - 1.0).abs() < 1e-3;
        t.check(
            &format!("spring {} (k={}, d={}) stable, no overshoot", mode.name(), pr.k, pr.d),
            ok,
            format!("t63 {:.0} ms, t95 {:.0} ms (doc {:.0}/{:.0}); peak {peak:.4}, 10 fps peak {peak10:.4}", t63 as f64 * 33.33, t95 as f64 * 33.33, d63 as f64 * 33.33, d95 as f64 * 33.33),
        );
    }
    // Through the whole pipeline at 30 fps: a dim blue scene, then a 1-frame white flash, then back.
    let dt = 1.0 / 30.0;
    let mut a = Ambient::new();
    fill(&mut px, 0x202060);
    let b0 = a.step(&px, dt, &pm).bright;
    let (mut cuts, mut dev, mut settle_edges, mut was) = (0, 0.0f64, 0, false);
    let mut last = Out::default();
    for f in 0..40 {
        fill(&mut px, if f == 20 { 0xFFFFFF } else { 0x202060 });
        last = a.step(&px, dt, &pm);
        cuts += u32::from(last.cut);
        settle_edges += u32::from(last.settled && !was);
        was = last.settled;
        dev = dev.max((last.bright - b0).abs());
    }
    t.check("1-frame white flash is not a cut (and never reaches the strip)", cuts == 0 && dev < 1.0, format!("cuts {cuts}, max bright change {dev:.2}"));
    t.check("settle flush: on once at rest, stays on while resting", settle_edges == 1 && last.settled, format!("{settle_edges} rest period(s)"));
    let dzs: Vec<_> = Mode::ALL.iter().map(|m| m.preset().dead_zone(false, true)).collect();
    t.check("settle flush dead zone = half the preset's, at least 2", dzs == [(4, 4, 2), (3, 3, 2), (2, 2, 2), (2, 2, 2)] && pm.preset.dead_zone(true, true) == (1, 1, 1), format!("{dzs:?}"));
    // The engine's send decision at rest, fed straight from the spring (white target, brightness only).
    for mode in [Mode::Moderate, Mode::Intense] {
        // slow drift (0.02 units/frame, below the rest thresholds): the flush re-sends once it is 2 units off
        let (_, sent, end) = bright_sends(mode, 130, 30, |f| 50.0 + 0.02 * f.saturating_sub(30) as f64);
        let drift_ok = (f64::from(sent) - end).abs() < 2.0 && sent >= 51;
        // rounding jitter at x.5 every frame: never sent
        let (jitter, _, _) = bright_sends(mode, 130, 30, |f| if f % 2 == 0 { 50.49 } else { 50.51 });
        t.check(
            &format!("{}: settle flush follows a slow drift, ignores x.5 jitter", mode.name()),
            drift_ok && jitter == 0,
            format!("drift sent {sent} for {end:.2}; jitter sends {jitter}"),
        );
    }
    // A blinking 4x2 white block on a dark-gray ring (caret blink, 16 frames): brightness flips 9/10 on
    // moderate (12/14, 14/16 on high/intense: those pass the presets' own 2-unit dead zone, as before). The settle
    // flush must add no sends of its own.
    for mode in Mode::ALL {
        let (mut a, p) = (Ambient::new(), params(mode));
        let (mut sent, mut n, mut total) = ((-1, -1, -1), 0, 0);
        for f in 0..330 {
            fill(&mut px, 0x303030);
            if (f / 16) % 2 == 1 {
                for y in 0..4 {
                    px[y * W..y * W + 8].fill(0xFFFFFF);
                }
            }
            let o = a.step(&px, dt, &p);
            let q = o.quantized();
            let (hsv, bri) = p.preset.sends(&o, q, sent);
            let (hsv0, bri0) = p.preset.sends(&Out { settled: false, ..o }, q, sent);
            if f >= 30 {
                n += u32::from(hsv && !hsv0) + u32::from(bri && !bri0);
                total += u32::from(hsv) + u32::from(bri);
            }
            if hsv {
                (sent.0, sent.1) = (q.0, q.1);
            }
            if bri {
                sent.2 = q.2;
            }
        }
        let ok = n == 0 && (mode == Mode::High || mode == Mode::Intense || total == 0);
        t.check(&format!("{}: blinking caret, the settle flush adds no sends", mode.name()), ok, format!("{n} flush sends, {total} sends in 10 s"));
    }
    // A 1-frame flash must not leak into the analysis state (dark state, held chroma, sticky winner).
    // (A) blue, then a dark scene (hue held at blue), a 1-frame white flash, dark again.
    let mut a = Ambient::new();
    fill(&mut px, 0x0000FF);
    for _ in 0..20 {
        a.step(&px, dt, &pm);
    }
    fill(&mut px, 0x040408);
    for _ in 0..20 {
        a.step(&px, dt, &pm);
    }
    let (mut cuts_a, mut oa) = (0, Out::default());
    for f in 0..21 {
        fill(&mut px, if f == 0 { 0xFFFFFF } else { 0x040408 });
        oa = a.step(&px, dt, &pm);
        cuts_a += u32::from(oa.cut);
    }
    t.check(
        "white flash in a dark scene: no cut, held hue stays blue",
        cuts_a == 0 && (oa.h - 240.0).abs() < 1.0 && oa.s > 0.99,
        format!("cuts {cuts_a}, h={:.0} s={:.2} b={:.1}", oa.h, oa.s, oa.bright),
    );
    // (B) red/blue 3040/2832 ring (red wins), a 1-frame full-blue flash, the same ring again.
    let mut a = Ambient::new();
    split(&mut px, 38);
    for _ in 0..20 {
        a.step(&px, dt, &pm);
    }
    let (mut cuts_b, mut ob) = (0, Out::default());
    for f in 0..21 {
        if f == 0 {
            fill(&mut px, 0x0000FF);
        } else {
            split(&mut px, 38);
        }
        ob = a.step(&px, dt, &pm);
        cuts_b += u32::from(ob.cut);
    }
    t.check(
        "blue flash does not steal the sticky hue winner",
        cuts_b == 0 && (ob.h < 1.0 || ob.h > 359.0) && ob.s > 0.99,
        format!("cuts {cuts_b}, h={:.0} s={:.2}", ob.h, ob.s),
    );
    // A real cut: dim blue -> bright red. Confirmed on the second red frame, snaps; brightCap 5/frame.
    let mut cut_run = |mode: Mode| {
        let p = params(mode);
        let mut a = Ambient::new();
        fill(&mut px, 0x202060);
        for _ in 0..20 {
            a.step(&px, dt, &p);
        }
        let mut prev_b = a.step(&px, dt, &p).bright;
        fill(&mut px, 0xFF0000);
        let (mut cut_at, mut max_step, mut first) = (None, 0.0f64, Out::default());
        for f in 0..30 {
            let o = a.step(&px, dt, &p);
            if o.cut && cut_at.is_none() {
                cut_at = Some(f);
                first = o;
            }
            max_step = max_step.max((o.bright - prev_b).abs());
            prev_b = o.bright;
        }
        (cut_at, first, max_step, prev_b)
    };
    let (cut_at, _, max_step, end) = cut_run(Mode::Moderate);
    t.check(
        "moderate: a scene cut glides (no snap), brightCap 5/frame, lands within 1 s",
        cut_at.is_none() && max_step <= 5.0 + 1e-9 && (end - 100.0).abs() < 0.5,
        format!("cut at {cut_at:?}, max bright step {max_step:.2}, end {end:.1}"),
    );
    let (cut_at, first, max_step, end) = cut_run(Mode::High);
    t.check(
        "high: scene cut confirmed on the next frame, snaps the hue, brightCap 10/frame",
        cut_at == Some(1) && first.s > 0.99 && (first.h < 1.0 || first.h > 359.0) && max_step <= 10.0 + 1e-9 && (end - 100.0).abs() < 0.01,
        format!("cut at {cut_at:?}, h={:.0} s={:.2}, max bright step {max_step:.2}, end {end:.1}", first.h, first.s),
    );
    let (cut_at, first, _, _) = cut_run(Mode::Intense);
    t.check("intense: cut snaps brightness too (no cap)", cut_at == Some(1) && (first.bright - 100.0).abs() < 0.01, format!("cut at {cut_at:?}, b={:.1}", first.bright));
    // A hue-winner flip on a nearly unchanged screen (the red/blue balance drifting a little) is not a cut: the
    // light glides between the hues. Red rows 48 <-> 18 of 72, moved one row per frame.
    let mut a = Ambient::new();
    let (mut flip_cuts, mut flips, mut max_jump) = (0, 0, 0.0f64);
    let (mut was_red, mut prev) = (true, Out::default());
    for f in 0..240usize {
        let k = f % 60;
        fill(&mut px, 0x0000FF);
        px[..if k < 30 { 48 - k } else { k - 12 } * W].fill(0xFF0000);
        let o = a.step(&px, dt, &pm);
        flip_cuts += u32::from(o.cut);
        let red = o.h < 60.0 || o.h > 300.0;
        if f > 0 {
            flips += u32::from(red != was_red);
            // chroma point (s cos h, s sin h): how far the emitted colour moves in one frame
            let at = |o: &Out| (o.s * o.h.to_radians().cos(), o.s * o.h.to_radians().sin());
            let ((x0, y0), (x1, y1)) = (at(&prev), at(&o));
            max_jump = max_jump.max((x1 - x0).hypot(y1 - y0));
        }
        (was_red, prev) = (red, o);
    }
    t.check("hue-winner flip glides, is not a cut", flip_cuts == 0 && flips > 0 && max_jump < 0.6, format!("cuts {flip_cuts}, flips {flips}, max step {max_jump:.2}"));
    // A slow fade is never a cut.
    let mut a = Ambient::new();
    let mut cuts = 0;
    for f in 0..90u32 {
        fill(&mut px, (40 + f * 2) * 0x010000 + 0x40);
        cuts += u32::from(a.step(&px, dt, &pm).cut);
    }
    t.check("slow fade is not a cut", cuts == 0, format!("{cuts}"));
    // A fast ramp (every frame a cut candidate) must not freeze the light until it ends.
    let pi = params(Mode::Intense);
    let mut a = Ambient::new();
    fill(&mut px, 40 * 0x010101);
    let mut b0 = 0.0;
    for _ in 0..20 {
        b0 = a.step(&px, dt, &pi).bright;
    }
    let mut ramp = Vec::new();
    for g in [96u32, 152, 208, 255] {
        fill(&mut px, g * 0x010101);
        ramp.push(a.step(&px, dt, &pi).bright);
    }
    t.check("intense: fast ramp is followed, not frozen", ramp[2] > b0 + 10.0, format!("from {b0:.1}: {ramp:.1?}"));

    // Per-frame analysis cost (crop + ring pass + pick + spring) on a mixed-colour frame.
    let mut seed = 0x1234_5678u32;
    for p in px.iter_mut() {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *p = seed >> 8;
    }
    let mut a = Ambient::new();
    let n = 20_000;
    let t0 = Instant::now();
    for _ in 0..n {
        std::hint::black_box(a.step(std::hint::black_box(&px), dt, &pm));
    }
    let us = t0.elapsed().as_secs_f64() * 1e6 / n as f64;
    t.check("analysis time per frame well under 0.2 ms", us < 200.0, format!("{us:.1} us/frame (mixed-colour frame, {n} frames)"));

    println!("Protocol:");
    let p = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let c1 = restore_cmds(&p(&["on", "1", "16711680", "4000", "0", "0", "80", "0"]), 10);
    let c2 = restore_cmds(&p(&["on", "2", "16711680", "2700", "0", "0", "35", "0"]), 10);
    let c3 = restore_cmds(&p(&["on", "3", "0", "4000", "120", "90", "60", "0"]), 10);
    t.check(
        "restore mode 1",
        c1[0] == "{\"id\":10,\"method\":\"set_rgb\",\"params\":[16711680,\"smooth\",500]}" && c1[1] == "{\"id\":11,\"method\":\"set_bright\",\"params\":[80,\"smooth\",500]}",
        &c1[0],
    );
    t.check("restore mode 2", c2[0] == "{\"id\":10,\"method\":\"set_ct_abx\",\"params\":[2700,\"smooth\",500]}" && c2[1].contains("[35,"), &c2[0]);
    t.check("restore mode 3", c3[0] == "{\"id\":10,\"method\":\"set_hsv\",\"params\":[120,90,\"smooth\",500]}" && c3[1].contains("[60,"), &c3[0]);
    let short = restore_cmds(&p(&["on"]), 1);
    t.check("restore with missing props uses safe defaults", short[0].contains("set_rgb") && short[1].contains("[50,"), &short[0]);
    let no_power = [&c1, &c2, &c3].iter().all(|cs| cs.iter().all(|c| !c.contains("set_power")));
    t.check("restore never uses set_power", no_power, "");
    let big = cmd(999999, "set_rgb", "16777215,\"smooth\",1000");
    let music = cmd(999999, "set_music", "1,\"255.255.255.255\",65535"); // the longest IPv4 text
    let gp = cmd(999999, "get_prop", &get_prop_params());
    let work = cmd(999999, "start_cf", &working_params());
    let fin = cmd(999999, "start_cf", &finished_params(16777215, 100));
    let hand = cmd(999999, "start_cf", &handback_params());
    t.check("handback = status-hook.js WORKING form (action 0)", hand.contains("[0,0,\"1800,1,16753960,75,1800,1,16742400,45\"]"), &hand);
    let sizes = [big.len(), music.len(), gp.len(), work.len(), fin.len(), hand.len()];
    t.check("messages well under 235 bytes", sizes.iter().all(|&n| n < MAX_MSG), format!("{sizes:?} bytes"));
    t.check("get_prop asks for music_on", gp.contains("\"flowing\",\"music_on\"]"), &gp);
    t.check("finished flow: 3 tuples, ends on the glow color", fin.contains("[3,1,\"2500,1,58970,70,4000,7,0,0,2500,1,16777215,100\"]"), &fin);
    t.check("working flow", work.contains("[0,1,\"1800,1,16753960,75,1800,1,16742400,45\"]"), &work);
    let mut buf: Vec<u8> = b"{\"method\":\"props\",\"params\":{\"power\":\"on\"}}\r\n{\"id\":7,\"res".to_vec();
    let l1 = take_line(&mut buf);
    let l2 = take_line(&mut buf);
    buf.extend_from_slice(b"ult\":[\"on\",\"2\",\"16711680\",\"4000\",\"0\",\"0\",\"75\",\"1\"]}\r\n");
    let l3 = take_line(&mut buf);
    let res = l3.as_deref().and_then(parse_result);
    let ok = l1.as_deref().is_some_and(|l| !is_reply_to(l, 7))
        && l2.is_none()
        && l3.as_deref().is_some_and(|l| is_reply_to(l, 7))
        && res.as_ref().is_some_and(|r| r.len() == 8 && r[6] == "75" && r[7] == "1");
    t.check("notification skipped, split reply joined", ok, l3.unwrap_or_default());
    t.check("id 7 does not match id 70", !is_reply_to("{\"id\":70,\"result\":[\"ok\"]}", 7) && is_reply_to("{\"id\": 7 ,\"result\":[\"ok\"]}", 7), "");
    t.check("error reply detected", is_error("{\"id\":3,\"error\":{\"code\":-1,\"message\":\"x\"}}") && !is_error("{\"id\":3,\"result\":[\"ok\"]}"), "");
    // Addresses below are TEST-NET (192.0.2.x, RFC 5737) placeholders.
    let ip = |d: u8| std::net::Ipv4Addr::new(192, 0, 2, d);
    t.check("ip-cache {} -> none (discovery)", strip_from_cache("{}").is_none(), "");
    let cache = "{\n  \"strip\": \"192.0.2.10\",\n  \"bulb\": \"192.0.2.11\"\n}";
    t.check("ip-cache strip entry", strip_from_cache(cache) == Some(ip(10)), "");
    t.check("ip-cache garbage -> none", strip_from_cache("not json").is_none() && strip_from_cache("{\"strip\":\"999.1.1.1\"}").is_none(), "");

    println!("Strip discovery and address order:");
    let reply = |loc: &str, model: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nCache-Control: max-age=3600\r\nDate: \r\nExt: \r\n{loc}\r\nServer: POSIX UPnP/1.0 YGLC/1\r\n\
             id: 0x0000000012345678\r\n{model}\r\nfw_ver: 18\r\nsupport: get_prop set_power\r\npower: on\r\nbright: 50\r\n\r\n"
        )
    };
    let strip = parse_ssdp_reply(&reply("Location: yeelight://192.0.2.10:55443", "model: stripe"));
    let upper = parse_ssdp_reply(&reply("LOCATION: YEELIGHT://192.0.2.11:55443", "MODEL: Color"));
    t.check(
        "SSDP reply: location + model (header names any case)",
        strip == Some(Found { ip: ip(10), model: "stripe".into() }) && upper == Some(Found { ip: ip(11), model: "color".into() }),
        format!("{strip:?} {upper:?}"),
    );
    let no_loc = parse_ssdp_reply(&reply("Location: http://192.0.2.10:55443", "model: stripe"));
    let name_loc = parse_ssdp_reply(&reply("Location: yeelight://strip.local:55443", "model: stripe"));
    t.check("SSDP reply without a yeelight:// IPv4 location -> ignored", no_loc.is_none() && name_loc.is_none() && parse_ssdp_reply("garbage").is_none(), "");
    let light = |d: u8, m: &str| Found { ip: ip(d), model: m.into() };
    let pick = |v: &[Found]| pick_strip(v).map(|f| f.ip);
    t.check(
        "pick: the strip among bulbs; one light alone; else none",
        pick(&[light(11, "color"), light(10, "stripe"), light(12, "mono")]) == Some(ip(10))
            && pick(&[light(11, "color")]) == Some(ip(11))
            && pick(&[light(11, "color"), light(11, "color")]) == Some(ip(11))
            && pick(&[light(11, "color"), light(12, "mono")]).is_none()
            && pick(&[]).is_none(),
        "",
    );
    let ini = "glow_on_start=1\r\n# strip_host=192.0.2.99\r\nstrip_host = 192.0.2.20\r\n";
    let host = util::ini_value(ini, "strip_host");
    let order = [
        configured_strip(host, Some(cache), None),
        configured_strip(util::ini_value("mode=high\r\n", "strip_host"), Some(cache), None),
        configured_strip(util::ini_value("strip_host=\r\n", "strip_host"), Some(cache), None),
        configured_strip(None, Some(cache), Some(ip(10))),
        configured_strip(None, Some("{}"), None),
        configured_strip(host, Some(cache), Some(ip(20))),
    ];
    t.check(
        "order: strip_host, then ip-cache.json (unless it just failed), then discovery",
        host == Some("192.0.2.20")
            && order[0] == Ok(Some((ip(20), StripFrom::Ini)))
            && order[1] == Ok(Some((ip(10), StripFrom::Cache)))
            && order[2] == Ok(Some((ip(10), StripFrom::Cache)))
            && order[3] == Ok(None)
            && order[4] == Ok(None)
            && order[5] == Ok(Some((ip(20), StripFrom::Ini))),
        format!("{order:?}"),
    );
    t.check("strip_host not an IPv4 address -> error, never another light", configured_strip(Some("strip.local"), Some(cache), None).is_err(), "");
    t.check("SSDP search message", SSDP_SEARCH.starts_with("M-SEARCH * HTTP/1.1\r\n") && SSDP_SEARCH.contains("ST: wifi_bulb\r\n") && SSDP_SEARCH.ends_with("\r\n\r\n"), "");

    println!("Tray logic:");
    t.check(
        "GLOW_ACTIVE owner must be a glow process",
        util::is_glow_image("C:\\x\\glow.exe")
            && util::is_glow_image("D:\\Y\\YEELIGHT-TRAY.EXE")
            && !util::is_glow_image("C:\\Windows\\System32\\notepad.exe")
            && !util::is_glow_image("C:\\x\\myglow.exe"),
        "",
    );
    let own_image_is_glow = std::env::current_exe().is_ok_and(|p| util::is_glow_image(&p.display().to_string()));
    t.check(
        "glow_owner_alive: own pid yes (when run as yeelight-tray.exe), pid 0 no",
        util::glow_owner_alive(std::process::id()) == own_image_is_glow && !util::glow_owner_alive(0),
        "",
    );
    t.check(
        "Start with Windows checked only for this exe",
        crate::tray::run_value_matches("\"C:\\Proj\\Yeelight-Tray.exe\"", "\"c:\\proj\\yeelight-tray.exe\"")
            && crate::tray::run_value_matches("C:\\proj\\yeelight-tray.exe", "\"C:\\proj\\yeelight-tray.exe\"")
            && !crate::tray::run_value_matches("\"C:\\other\\yeelight-tray.exe\"", "\"C:\\proj\\yeelight-tray.exe\"")
            && !crate::tray::run_value_matches("", "\"C:\\proj\\yeelight-tray.exe\""),
        "",
    );
    let now = 1_800_000_000u64;
    let mut g = GlowCtl::default();
    t.check("pause ignored while glow is off", !g.pause(now, 30) && !g.paused(), "");
    g.set(true);
    t.check("on -> engine runs", g.want_run(), "");
    t.check("pause 30 min", g.pause(now, 30) && g.paused_until == Some(now + 1800) && !g.want_run() && g.on, "");
    t.check("still paused before the time", !g.tick(now + 1799) && g.paused(), "");
    t.check("auto-resumes at the time", g.tick(now + 1800) && !g.paused() && g.want_run(), "");
    g.pause(now, 60);
    t.check("pause 1 hour", g.paused_until == Some(now + 3600), "");
    g.toggle();
    t.check("click while paused resumes (stays on)", g.on && !g.paused(), "");
    g.pause(now, 30);
    g.set(false);
    t.check("off clears the pause", !g.on && !g.paused(), "");
    g.set(true);
    g.pause(now, 30);
    g.set(true);
    t.check("explicit on clears the pause", g.want_run(), "");
    g.toggle();
    t.check("click toggles off", !g.on, "");
    let paused = GlowCtl { on: true, paused_until: Some(now + 600) };
    let on = GlowCtl { on: true, paused_until: None };
    let off = GlowCtl::default();
    t.check("tooltip off", ctl::tooltip(&off, "", EngineState::Idle) == "Yeelight glow: off", ctl::tooltip(&off, "", EngineState::Idle));
    t.check("tooltip on", ctl::tooltip(&on, "", EngineState::Glowing) == "Yeelight glow: on", "");
    t.check("tooltip paused", ctl::tooltip(&paused, "19:30", EngineState::Idle) == "Yeelight glow: paused until 19:30", ctl::tooltip(&paused, "19:30", EngineState::Idle));
    t.check("tooltip Claude", ctl::tooltip(&on, "", EngineState::Claude) == "Yeelight glow: Claude working", "");
    t.check("tooltip strip off", ctl::tooltip(&on, "", EngineState::StripOff) == "Yeelight glow: strip off - waiting", "");
    t.check(
        "tooltip / status no strip found",
        ctl::tooltip(&on, "", EngineState::NoStrip) == "Yeelight glow: no strip found - retrying"
            && ctl::decode_status(ctl::encode_status(&on, now, EngineState::NoStrip, true)).is_some_and(|s| s.state == EngineState::NoStrip)
            && EngineState::NoStrip.name() == "no_strip"
            && ctl::icon_kind(&on, EngineState::NoStrip, 0x123456) == IconKind::Waiting,
        "",
    );
    t.check("resume menu label", ctl::resume_label("19:30") == "Resume now (paused until 19:30)", "");
    t.check("HH:MM format", util::fmt_hhmm(9, 5) == "09:05" && util::local_hhmm(now).len() == 5, util::local_hhmm(now));
    t.check(
        "icon kinds",
        ctl::icon_kind(&off, EngineState::Glowing, 0x123456) == IconKind::Off
            && ctl::icon_kind(&paused, EngineState::Glowing, 0x123456) == IconKind::Paused
            && ctl::icon_kind(&on, EngineState::Glowing, 0x123456) == IconKind::Color(0x123456)
            && ctl::icon_kind(&on, EngineState::Claude, 0x123456) == IconKind::Color(ctl::CLAUDE_ORANGE)
            && ctl::icon_kind(&on, EngineState::StripOff, 0x123456) == IconKind::Waiting,
        "",
    );
    let st = ctl::decode_status(ctl::encode_status(&paused, now, EngineState::Busy, true));
    t.check(
        "status word round trip",
        st.is_some_and(|s| s.on && s.paused && s.claude_enabled && s.state == EngineState::Busy && s.pause_left_secs == 600)
            && ctl::decode_status(0).is_none(),
        format!("{st:?}"),
    );
    let j = ctl::status_json(st.as_ref(), 42, Some("19:30"));
    t.check("status JSON", j.contains("\"running\":true") && j.contains("\"paused_until\":\"19:30\"") && j.contains("\"state\":\"paused\""), &j);
    t.check("status JSON not running", ctl::status_json(None, 0, None).starts_with("{\"running\":false"), "");
    t.check(
        "pop menu choice (Normal = preset default; a hand-set 1.6 checks nothing)",
        ctl::pop_index(None) == Some(1) && ctl::pop_index(Some(1.0)) == Some(0) && ctl::pop_index(Some(2.3)) == Some(2) && ctl::pop_index(Some(1.6)).is_none() && ctl::pop_index(Some(1.5)).is_none(),
        "",
    );
    t.check(
        "intensity names",
        Mode::parse(" Intense ") == Some(Mode::Intense) && Mode::parse("x").is_none() && Mode::from_index(9) == Mode::Intense && Mode::default() == Mode::Moderate,
        "",
    );
    let s = Settings::parse("glow_on_start=1\r\npop=2.3\nfps=99\ngarbage\n# x=1\nmode=HIGH\ngamma=1.4\nwb=1, 0.6,0.3\nbright_max=80\nstrip_host=192.0.2.10\n");
    t.check(
        "settings parse",
        s.glow_on_start && s.pop == Some(2.3) && s.fps == 60 && s.mode == Mode::High && s.gamma == Some(1.4) && s.wb == [1.0, 0.6, 0.3] && s.bright_max == 80.0,
        format!("{s:?}"),
    );
    let old = Settings::parse("glow_on_start=0\npop=1.7\nfps=30\n");
    t.check("old ini: pop=1.7 (old Normal) -> preset default", old.pop.is_none() && old.mode == Mode::Moderate && old.gamma.is_none() && old.wb == [1.0; 3], format!("{old:?}"));
    let always = Settings::parse("glow_on_start=0\nalways_glow_on_start=1\n");
    t.check(
        "always_glow_on_start: glow starts on although it was last off",
        always.starts_glowing() && !always.glow_on_start && Settings::parse(&always.format()) == always && !old.starts_glowing() && s.starts_glowing(),
        format!("{always:?}"),
    );
    let bad = Settings::parse("mode=loud\ngamma=0\nwb=1,2\nbright_max=x\npop=default\n");
    t.check("settings garbage -> defaults", bad == Settings::default(), format!("{bad:?}"));
    t.check(
        "settings round trip",
        Settings::parse(&s.format()) == s && Settings::parse(&Settings::default().format()) == Settings::default() && Settings::parse("") == Settings::default(),
        s.format().replace("\r\n", " "),
    );
    for (kind, name) in [(IconKind::Off, "off"), (IconKind::Paused, "paused"), (IconKind::Waiting, "waiting"), (IconKind::Color(0x00FF00), "green")] {
        let n = 32;
        let px = crate::icon::icon_pixels(kind, n);
        let at = |x: i32, y: i32| {
            let i = ((y * n + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        let corner_clear = at(0, 0)[3] == 0 && at(n - 1, n - 1)[3] == 0;
        let ok = px.len() == (n * n * 4) as usize
            && corner_clear
            && match kind {
                IconKind::Color(_) => at(16, 16) == [0, 255, 0, 255],
                IconKind::Waiting => at(16, 16)[3] == 0 && at(16, 3)[3] > 200,
                IconKind::Paused => at(12, 16)[0] > 200 && at(16, 16)[0] < 128,
                IconKind::Off => at(16, 16)[3] == 255,
            };
        t.check(&format!("icon {name}"), ok, format!("center {:?}", at(16, 16)));
    }

    println!("Claude status watcher (temp dir):");
    let tmp = std::env::temp_dir().join(format!("yeelight-tray-selftest-{}", std::process::id()));
    if std::fs::create_dir_all(&tmp).is_ok() {
        let paths = Paths::new(tmp.clone());
        let mut w = ClaudeWatch::new();
        let mut line = String::new();
        t.check("no file -> nothing", !w.poll(&paths, &mut line) && line.is_empty(), "");
        let _ = std::fs::write(&paths.status, "working 123");
        t.check("working", w.poll(&paths, &mut line) && line == "working 123", &line);
        t.check("unchanged -> no event", !w.poll(&paths, &mut line), "");
        std::thread::sleep(Duration::from_millis(20));
        let _ = std::fs::write(&paths.status, "finished 456");
        t.check("finished", w.poll(&paths, &mut line) && line == "finished 456", &line);
        let _ = std::fs::write(&paths.disabled, "");
        let mut w2 = ClaudeWatch::new();
        let mut l2 = "working 1".to_string();
        t.check("DISABLED -> idle", w2.poll(&paths, &mut l2) && l2 == "idle disabled", &l2);
        let _ = std::fs::remove_file(&paths.disabled);
        let _ = std::fs::remove_file(&paths.status);
        t.check("file removed -> idle", w.poll(&paths, &mut line) && line == "idle missing", &line);
        // Session start after a pause: the hook's own state wins over an out-of-date CLAUDE_STATUS.
        let _ = std::fs::write(&paths.status, "working 1");
        let _ = std::fs::write(&paths.hook_state, "{\n  \"sessions\": {},\n  \"shown\": \"idle\",\n  \"failedAt\": 0\n}");
        let mut w3 = ClaudeWatch::new();
        let mut l3 = String::new();
        let seeded = w3.seed(&paths, &mut l3);
        t.check("resume: stale 'working' in CLAUDE_STATUS ignored when the hook shows idle", !seeded && !w3.poll(&paths, &mut l3) && l3.is_empty(), &l3);
        std::thread::sleep(Duration::from_millis(20));
        let _ = std::fs::write(&paths.status, "working 2");
        t.check("then follows the next write", w3.poll(&paths, &mut l3) && l3 == "working 2", &l3);
        let _ = std::fs::write(&paths.status, "finished 1");
        let _ = std::fs::write(&paths.hook_state, "{\"sessions\":{},\"shown\":\"working\"}");
        let mut w4 = ClaudeWatch::new();
        let mut l4 = String::new();
        let seeded = w4.seed(&paths, &mut l4);
        t.check("resume: hook shows working -> working", seeded && l4.starts_with("working") && !w4.poll(&paths, &mut l4), &l4);
        let _ = std::fs::remove_file(&paths.status);
        let mut w5 = ClaudeWatch::new();
        let mut l5 = String::new();
        let seeded = w5.seed(&paths, &mut l5);
        t.check("seeded working kept while CLAUDE_STATUS was never written", seeded && !w5.poll(&paths, &mut l5) && l5.starts_with("working"), &l5);
        t.check("json_str_value", json_str_value("{\"a\": 1, \"shown\" : \"idle\"}", "shown") == Some("idle") && json_str_value("{}", "shown").is_none(), "");
        // A menu change merges into the ini on disk: a hand edit made since startup survives.
        let ini = tmp.join("yeelight-tray.ini");
        let startup = Settings::default();
        let _ = std::fs::write(&ini, "mode=moderate\ngamma=1.0\nwb=1,0.9,0.8\nbright_max=70\n");
        Settings::save_merged(&ini, &startup, |s| s.pop = Some(util::POP_STRONG));
        let merged = Settings::load(&ini);
        let _ = std::fs::remove_file(&ini);
        Settings::save_merged(&ini, &Settings { bright_max: 60.0, ..startup }, |s| s.mode = Mode::High);
        let fresh = Settings::load(&ini);
        t.check(
            "ini: menu change keeps hand edits; no file -> in-memory copy",
            merged.pop == Some(util::POP_STRONG) && merged.gamma == Some(1.0) && merged.wb == [1.0, 0.9, 0.8] && merged.bright_max == 70.0 && fresh.mode == Mode::High && fresh.bright_max == 60.0,
            format!("{merged:?}"),
        );
        // Lines the tray does not own (strip_host, comments, unknown keys) survive every write.
        let _ = std::fs::write(&ini, "; a comment\r\nmode=subtle\r\nstrip_host=192.0.2.10\r\nfuture_key=x\r\nmode=subtle\r\n");
        Settings::save_merged(&ini, &startup, |s| s.mode = Mode::Intense);
        let after_menu = std::fs::read_to_string(&ini).unwrap_or_default();
        Settings { glow_on_start: true, ..startup }.save(&ini);
        let after_save = std::fs::read_to_string(&ini).unwrap_or_default();
        let _ = std::fs::remove_file(&ini);
        let kept = |t: &str| {
            t.starts_with("; a comment\r\nmode=intense\r\nstrip_host=192.0.2.10\r\nfuture_key=x\r\n")
                && util::ini_value(t, "strip_host") == Some("192.0.2.10")
                && t.matches("mode=").count() == 2
                && !t.contains("mode=subtle")
        };
        t.check(
            "ini: strip_host, comments and unknown keys kept; managed keys replaced in place",
            kept(&after_menu) && Settings::parse(&after_menu).mode == Mode::Intense && Settings::parse(&after_save).glow_on_start && after_save.contains("strip_host=192.0.2.10\r\n"),
            after_menu.replace("\r\n", " | "),
        );
        let _ = std::fs::remove_dir_all(&tmp);
    } else {
        t.check("temp dir", false, tmp.display().to_string());
    }

    // Capture benchmark.
    let fps = 30u32;
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    println!("Capture (primary screen {sw}x{sh} -> {W}x{H} COLORONCOLOR):");
    let (ws_before, pws_before, _) = memory_mb();
    println!("  working set before capture {ws_before:.1} MB (private {pws_before:.1} MB)");
    match Capture::new() {
        None => t.check("capture init", false, "GDI objects could not be created"),
        Some(mut cap) => {
            cap.grab(); // warm-up
            let cpu0 = cpu_ms();
            let (mut sum, mut max, mut ok_count) = (0.0f64, 0.0f64, 0);
            for _ in 0..200 {
                let t0 = Instant::now();
                if cap.grab() {
                    ok_count += 1;
                }
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                sum += ms;
                max = max.max(ms);
            }
            let cpu = cpu_ms() - cpu0;
            println!("  200 frames: avg {:.1} ms, max {:.1} ms, ok {ok_count}/200", sum / 200.0, max);
            println!("  CPU {:.2} ms/frame -> about {:.1}% of one core at {fps} fps (before sleeping)", cpu / 200.0, cpu / 200.0 * fps as f64 / 10.0);
            let mut a = Ambient::new();
            let s = a.analyze(cap.pixels(), &pm);
            let non_black = cap.pixels().iter().filter(|&&v| v & 0xFFFFFF != 0).count();
            println!(
                "  current screen -> rgb {:06X}{}, bright {:.1}, non-black px {non_black}/{}",
                s.rgb(),
                if s.dark { " (dark: would keep previous color)" } else { "" },
                s.bright,
                W * H
            );
            let n = 5000;
            let t0 = Instant::now();
            for _ in 0..n {
                std::hint::black_box(a.step(std::hint::black_box(cap.pixels()), 1.0 / 30.0, &pm));
            }
            println!("  analysis on this screen: {:.1} us/frame", t0.elapsed().as_secs_f64() * 1e6 / n as f64);
            t.check("capture returned real pixels", ok_count == 200 && non_black > 0, "");

            // Paced run at the target fps (capture + analysis, same pacing as the engine).
            let secs = 3.0;
            println!("Paced run: {secs}s at {fps} fps (capture + analysis, no network):");
            let cpu0 = cpu_ms();
            let clock = Instant::now();
            let interval = 1000.0 / fps as f64;
            let (mut next, mut frames) = (0.0f64, 0u32);
            let mut a = Ambient::new();
            while clock.elapsed().as_secs_f64() < secs {
                if cap.grab() {
                    std::hint::black_box(a.step(cap.pixels(), 1.0 / fps as f64, &pm));
                }
                frames += 1;
                next += interval;
                let now = clock.elapsed().as_secs_f64() * 1000.0;
                if next < now - interval {
                    next = now;
                }
                if next > now {
                    std::thread::sleep(Duration::from_secs_f64((next - now) / 1000.0));
                }
            }
            let wall = clock.elapsed().as_secs_f64() * 1000.0;
            let cpu = cpu_ms() - cpu0;
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
            let achieved = frames as f64 * 1000.0 / wall;
            println!(
                "  achieved {achieved:.1} fps, CPU {:.1}% of one core ({:.2}% of all {cores} logical cores)",
                cpu / wall * 100.0,
                cpu / wall * 100.0 / cores as f64
            );
            t.check("frame pacing ~30 fps", (27.0..=31.0).contains(&achieved), format!("{achieved:.1} fps"));
            let (ws, pws, private) = memory_mb();
            println!(
                "Memory while capturing: working set {ws:.1} MB (informational{}; the GDI screen readback is shared memory \
                 and varies between runs), private {pws:.1} MB, private commit {private:.1} MB",
                if ws < 10.0 { "" } else { ": over the 10 MB target while glowing" }
            );
            t.check("private working set while capturing < 10 MB", pws < 10.0, format!("{pws:.1} MB"));
        }
    }
    // Capture released (glow off / paused): the engine trims the working set after every session.
    util::trim_working_set();
    std::thread::sleep(Duration::from_millis(300));
    let (ws, pws, _) = memory_mb();
    t.check("working set after capture released + trim < 10 MB (off / paused)", ws < 10.0, format!("{ws:.1} MB, private {pws:.1} MB"));
    println!("{}", if t.fails == 0 { "ALL CHECKS PASSED".to_string() } else { format!("{} CHECK(S) FAILED", t.fails) });
    i32::from(t.fails != 0)
}
