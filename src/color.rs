//! Pure color math: the ambient pipeline of docs/ambient-algorithm.md and the HSV helpers.
//!
//! Per frame: black-border crop (letterbox / pillarbox), static-cell mask (areas that stay put while the screen
//! changes: HUDs, taskbars, toolbars, logos), one pass over the edge ring of the content box in linear light, colour of interest from the winning 45-degree hue window (24 bins, sticky winner), the
//! preset's pop, brightness = V of the whole-ring linear mean ^ gamma, dark-scene hysteresis, an adaptive
//! scene-cut detector, and a HyperHDR-style spring (4+ substeps) on the chroma RGB and on brightness.
//! Nothing here allocates per frame.
//! Rounding is half to even (`round_ties_even`) throughout.

/// Size of the downscaled capture.
pub const W: usize = 128;
pub const H: usize = 72;

/// Rows / columns whose brightest channel is below this (5% of 255) count as black bars.
const BORDER_THRESHOLD: u32 = 13;
/// A new border is adopted after this many consecutive identical detections (Hyperion borderFrameCnt).
pub const BORDER_FRAMES: u32 = 50;
const MAX_BAND_H: usize = 22;
const MAX_BAND_W: usize = 38;
const BINS: usize = 24;
/// Dark-scene hysteresis on Ve (Philips US7859595 T1 / T2).
const DARK_ENTER: f64 = 0.05;
const DARK_LEAVE: f64 = 0.08;
const CUT_HISTORY: usize = 15;
/// The spring counts as resting below these (per second / absolute, 0..1 units).
const REST_V: f64 = 0.01;
const REST_X: f64 = 0.003;
/// The spring counts as moving (fine-step sends) when a channel or the brightness is this far off target.
const MOVING_X: f64 = 0.03;
/// Frames at rest before the settle flush applies (it stays on while the spring rests).
const SETTLE_FRAMES: u32 = 5;
/// The settle flush's thresholds never go below this, so rounding jitter or a 1-unit flip at rest is not sent.
const SETTLE_MIN_DZ: i32 = 2;
const INV255: f64 = 1.0 / 255.0;
/// Static-cell (HUD) filter. A cell has changed when a channel moved more than this since the last screen change.
const CELL_DIFF: u32 = 24;
/// A screen change: at least this share of all cells differs from the snapshot, on two frames in a row
/// (a 1-frame flash is not one).
const SCENE_SHARE: f64 = 0.25;
/// Per-cell score: +1 for each screen change the cell sat through unchanged, -1 for each it changed in.
/// Masked (HUD, taskbar, black margin, logo) at HUD_SCORE or more. The asymmetry is the hysteresis: one
/// change in a well-known HUD cell (an HP tick, the cursor) does not unmask it.
const HUD_SCORE: u8 = 2;
const HUD_SCORE_MAX: u8 = 4;
/// Live cells needed to use the masked ring; with fewer, all live cells of the content box; with fewer
/// still, the plain ring (no filter).
const MIN_LIVE: u32 = 144;

/// Which pixels a frame's colour came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The edge ring without its static (HUD) cells. With no static cells this is the plain ring.
    Ring,
    /// The live ring was too thin: every live cell of the content box.
    Live,
    /// Too few live cells anywhere: the plain ring, static cells included.
    Plain,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Ring => "ring",
            Source::Live => "live",
            Source::Plain => "plain",
        }
    }
}

/// True when any channel of two 0x??RRGGBB pixels differs by more than CELL_DIFF.
#[inline(always)]
fn cell_changed(a: u32, b: u32) -> bool {
    let d = |s: u32| ((a >> s) & 255).abs_diff((b >> s) & 255) > CELL_DIFF;
    d(16) || d(8) || d(0)
}

/// Intensity presets (Hue Sync names). Every number is from the doc's "Modes" section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Subtle,
    #[default]
    Moderate,
    High,
    Intense,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Preset {
    /// Spring stiffness and damping.
    pub k: f64,
    pub d: f64,
    pub pop: f64,
    /// Brightness gamma (gB).
    pub gamma: f64,
    pub cut_min: f64,
    pub cut_fade_ms: i32,
    /// Max brightness change per frame (1..100 units); infinite = off.
    pub bright_cap: f64,
    /// Dead zone: hue degrees, saturation and brightness units.
    pub dz_hue: i32,
    pub dz_sat: i32,
    pub dz_bri: i32,
    /// The previous hue winner is kept while its pooled weight is at least this share of the best.
    pub sticky: f64,
    /// A confirmed scene cut snaps the spring; false = the spring glides through cuts too.
    pub snap: bool,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Subtle, Mode::Moderate, Mode::High, Mode::Intense];

    /// The ini spelling.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Subtle => "subtle",
            Mode::Moderate => "moderate",
            Mode::High => "high",
            Mode::Intense => "intense",
        }
    }

    /// The menu spelling.
    pub fn label(self) -> &'static str {
        match self {
            Mode::Subtle => "Subtle",
            Mode::Moderate => "Moderate",
            Mode::High => "High",
            Mode::Intense => "Intense",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name().eq_ignore_ascii_case(s.trim()))
    }

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn from_index(i: usize) -> Mode {
        Mode::ALL[i.min(Mode::ALL.len() - 1)]
    }

    pub fn preset(self) -> Preset {
        let p = |k, d, pop, gamma, cut_min, cut_fade_ms, bright_cap, dz: (i32, i32, i32), sticky, snap| Preset {
            k,
            d,
            pop,
            gamma,
            cut_min,
            cut_fade_ms,
            bright_cap,
            dz_hue: dz.0,
            dz_sat: dz.1,
            dz_bri: dz.2,
            sticky,
            snap,
        };
        match self {
            Mode::Subtle => p(40.0, 13.4, 1.2, 1.7, 0.45, 400, 3.0, (8, 8, 4), 0.6, false),
            Mode::Moderate => p(150.0, 26.0, 1.5, 1.5, 0.30, 200, 5.0, (6, 6, 3), 0.7, false),
            Mode::High => p(400.0, 42.4, 1.7, 1.3, 0.25, 100, 10.0, (4, 4, 2), 0.85, true),
            Mode::Intense => p(1000.0, 67.0, 2.0, 1.2, 0.20, 40, f64::INFINITY, (3, 3, 2), 0.9, true),
        }
    }
}

impl Preset {
    /// Dead-zone thresholds (hue degrees, saturation, brightness) for one frame. A confirmed cut sends any change
    /// of 1 unit. At rest (settle flush) half the dead zone, at least SETTLE_MIN_DZ: the light never parks more
    /// than about half the dead zone off-target, and a 1-unit flip or rounding jitter at rest is never sent.
    pub fn dead_zone(&self, cut: bool, settled: bool) -> (i32, i32, i32) {
        let half = |dz: i32| ((dz + 1) / 2).max(SETTLE_MIN_DZ).min(dz);
        if cut {
            (1, 1, 1)
        } else if settled {
            (half(self.dz_hue), half(self.dz_sat), half(self.dz_bri))
        } else {
            (self.dz_hue, self.dz_sat, self.dz_bri)
        }
    }

    /// The engine's send decision: (send set_hsv, send set_bright) for the quantized output `q`, given the last
    /// sent (hue, sat, bright), -1 = nothing sent yet. The hue only counts when either side has saturation >= 15.
    pub fn sends(&self, out: &Out, q: (i32, i32, i32), sent: (i32, i32, i32)) -> (bool, bool) {
        // Mid-glide every step counts (one smooth glide, not a staircase of dead-zone-sized steps).
        let (dz_hue, dz_sat, dz_bri) = if out.moving { (2, 1, 1) } else { self.dead_zone(out.cut, out.settled) };
        let hue_moved = sent.0 < 0 || (hue_dist(q.0, sent.0) >= dz_hue && q.1.max(sent.1) >= 15);
        (hue_moved || (q.1 - sent.1).abs() >= dz_sat, sent.2 < 0 || (q.2 - sent.2).abs() >= dz_bri)
    }
}

/// Everything the pipeline needs for one frame: the preset plus the user's overrides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub preset: Preset,
    pub pop: f64,
    pub gamma: f64,
    /// White-balance trim, linear per-channel gains.
    pub wb: [f64; 3],
    /// Brightness sent for a full-white edge (1..100).
    pub bright_max: f64,
}

impl Params {
    /// `pop` / `gamma` None = the preset's value.
    pub fn new(mode: Mode, pop: Option<f64>, gamma: Option<f64>, wb: [f64; 3], bright_max: f64) -> Params {
        let preset = mode.preset();
        Params { preset, pop: pop.unwrap_or(preset.pop), gamma: gamma.unwrap_or(preset.gamma), wb, bright_max: bright_max.clamp(1.0, 100.0) }
    }
}

/// sRGB decode (EOTF), 0..1 -> linear.
fn eotf(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// sRGB encode (OETF), linear -> 0..1.
pub fn oetf(x: f64) -> f64 {
    let x = x.max(0.0);
    if x <= 0.0031308 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// The raw (unsmoothed) target of one frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Target {
    /// Chroma after pop, max channel 1 (held while dark).
    pub c: [f64; 3],
    /// Hue (degrees) and saturation (0..1) of `c`.
    pub h: f64,
    pub s: f64,
    /// Target brightness 1..bright_max.
    pub bright: f64,
    /// Dark scene: chroma held, brightness at the floor.
    pub dark: bool,
    /// Encoded whole-ring mean RGB (0..1), for the cut detector: unlike `c` it does not jump when the hue
    /// winner flips on a nearly unchanged screen.
    pub mean: [f64; 3],
}

impl Target {
    pub fn rgb(&self) -> u32 {
        to_rgb(self.c[0] * 255.0, self.c[1] * 255.0, self.c[2] * 255.0)
    }
}

/// The smoothed output of one frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Out {
    pub h: f64,
    pub s: f64,
    /// 1..100
    pub bright: f64,
    /// A scene cut was confirmed this frame (the spring snapped).
    pub cut: bool,
    /// The spring has been at rest for at least SETTLE_FRAMES frames (settle flush: narrower dead zone).
    pub settled: bool,
    /// The spring is well off its target (a real glide, not jitter): send fine steps.
    pub moving: bool,
}

impl Out {
    /// The integers sent to the strip: hue 0..359, saturation 0..100, brightness 1..100.
    pub fn quantized(&self) -> (i32, i32, i32) {
        let h = (wrap360(self.h).round_ties_even() as i32) % 360;
        let s = ((self.s * 100.0).round_ties_even() as i32).clamp(0, 100);
        let b = (self.bright.round_ties_even() as i32).clamp(1, 100);
        (h, s, b)
    }
}

/// Cut-detector sample: the encoded whole-ring mean RGB.
#[derive(Clone, Copy, Debug, Default)]
struct Cue([f64; 3]);

impl Cue {
    /// Largest channel difference.
    fn dist(&self, o: &Cue) -> f64 {
        (0..3).map(|i| (self.0[i] - o.0[i]).abs()).fold(0.0, f64::max)
    }
}

/// Per-frame sums of the ring pass (on the stack, zeroed every frame).
struct Acc {
    n: u32,
    /// Unweighted linear sums (brightness).
    sr: f64,
    sg: f64,
    sb: f64,
    /// Neutral pixels, weighted.
    gw: f64,
    gr: f64,
    gg: f64,
    gb: f64,
    /// Chromatic pixels per 15-degree hue bin, weighted.
    bw: [f64; BINS],
    br: [f64; BINS],
    bg: [f64; BINS],
    bb: [f64; BINS],
}

impl Acc {
    fn new() -> Acc {
        Acc { n: 0, sr: 0.0, sg: 0.0, sb: 0.0, gw: 0.0, gr: 0.0, gg: 0.0, gb: 0.0, bw: [0.0; BINS], br: [0.0; BINS], bg: [0.0; BINS], bb: [0.0; BINS] }
    }

    #[inline(always)]
    fn add(&mut self, v: u32, lin: &[f64; 256]) {
        let (r, g, b) = ((v >> 16) & 255, (v >> 8) & 255, v & 255);
        let (lr, lg, lb) = (lin[r as usize], lin[g as usize], lin[b as usize]);
        self.n += 1;
        self.sr += lr;
        self.sg += lg;
        self.sb += lb;
        let mx = r.max(g).max(b);
        if mx == 0 {
            self.gw += 0.005; // black: weight floor, adds no color
            return;
        }
        let mn = r.min(g).min(b);
        let c = (mx - mn) as f64;
        let mxf = mx as f64;
        let s = c / mxf;
        let w = s * s * mxf * INV255 + 0.005; // small gray floor: saturated areas dominate the pick
        if s >= 0.15 && mxf >= 0.08 * 255.0 {
            let (rf, gf, bf) = (r as f64, g as f64, b as f64);
            let h = if mx == r {
                let h = 60.0 * (gf - bf) / c;
                if h < 0.0 {
                    h + 360.0
                } else {
                    h
                }
            } else if mx == g {
                60.0 * ((bf - rf) / c + 2.0)
            } else {
                60.0 * ((rf - gf) / c + 4.0)
            };
            let j = ((h * (1.0 / 15.0)) as usize).min(BINS - 1);
            self.bw[j] += w;
            self.br[j] += w * lr;
            self.bg[j] += w * lg;
            self.bb[j] += w * lb;
        } else {
            self.gw += w;
            self.gr += w * lr;
            self.gg += w * lg;
            self.gb += w * lb;
        }
    }
}

/// One spring update (HyperHDR InfiniteHybridRgbInterpolator, semi-implicit Euler) over `dt` seconds:
/// 4 substeps per 30 fps frame, more for longer frames (dt is clamped to 0.1 s).
pub fn spring(x: &mut [f64], v: &mut [f64], t: &[f64], k: f64, d: f64, dt: f64) {
    let dt = dt.clamp(0.0, 0.1);
    let n = ((dt * 120.0 - 1e-9).ceil() as usize).max(4);
    let h = dt / n as f64;
    for _ in 0..n {
        for i in 0..x.len() {
            let a = k * (t[i] - x[i]) - d * v[i];
            v[i] += a * h;
            x[i] += v[i] * h;
        }
    }
    for i in 0..x.len() {
        if (t[i] - x[i]).abs() < 1.4e-4 && v[i].abs() < 5e-4 {
            x[i] = t[i];
            v[i] = 0.0;
        }
    }
}

/// The whole per-session pipeline state.
pub struct Ambient {
    lin: [f64; 256],
    /// Bars in use (bandW, bandH), the candidate and how many frames in a row it was seen.
    band: (usize, usize),
    cand: (usize, usize),
    cand_frames: u32,
    ring_px: u32,
    winner: Option<usize>,
    dark: bool,
    /// Last chroma target, held while dark.
    held: [f64; 3],
    /// (winner, held, dark) before the last analysed frame: restored when that frame is a new cut candidate,
    /// so a 1-frame flash leaves no lasting state.
    before: (Option<usize>, [f64; 3], bool),
    // cut detector
    prev: Option<Cue>,
    /// A cut candidate waiting for confirmation: (candidate, the cue before it).
    pending: Option<(Cue, Cue)>,
    hist: [f64; CUT_HISTORY],
    hist_n: usize,
    hist_i: usize,
    // spring: r, g, b (0..1), brightness (0..1)
    started: bool,
    tgt: [f64; 4],
    x: [f64; 4],
    v: [f64; 4],
    /// Brightness actually emitted (after brightCap), 0..1.
    out_b: f64,
    rest_frames: u32,
    // HUD filter (allocated once): the frame at the last screen change, per-cell scores, a change seen
    // on the previous frame (waiting for confirmation), and how many cells are masked.
    hud_snap: Vec<u32>,
    hud_score: Vec<u8>,
    hud_init: bool,
    hud_pending: bool,
    hud_cells: u32,
    source: Source,
}

impl Default for Ambient {
    fn default() -> Self {
        Self::new()
    }
}

impl Ambient {
    pub fn new() -> Ambient {
        let mut lin = [0.0; 256];
        for (i, l) in lin.iter_mut().enumerate() {
            *l = eotf(i as f64 / 255.0);
        }
        Ambient {
            lin,
            band: (0, 0),
            cand: (0, 0),
            cand_frames: 0,
            ring_px: 0,
            winner: None,
            dark: false,
            held: [1.0; 3],
            before: (None, [1.0; 3], false),
            prev: None,
            pending: None,
            hist: [0.0; CUT_HISTORY],
            hist_n: 0,
            hist_i: 0,
            started: false,
            tgt: [0.0; 4],
            x: [0.0; 4],
            v: [0.0; 4],
            out_b: 0.0,
            rest_frames: 0,
            hud_snap: vec![0; W * H],
            hud_score: vec![0; W * H],
            hud_init: false,
            hud_pending: false,
            hud_cells: 0,
            source: Source::Ring,
        }
    }

    /// Cells masked as static (HUD) and where the last frame's colour came from.
    pub fn hud(&self) -> (u32, Source) {
        (self.hud_cells, self.source)
    }

    /// Black bars in use: (columns each side, rows each side).
    pub fn border(&self) -> (usize, usize) {
        self.band
    }

    /// Pixels in the last frame's edge ring.
    pub fn ring_px(&self) -> u32 {
        self.ring_px
    }

    /// Start (or resume after a pause): the next frame snaps the spring to its target, the cut history
    /// starts over. Border, dark state, hue winner and the HUD mask are kept.
    pub fn restart(&mut self) {
        self.started = false;
        self.hud_pending = false;
        self.prev = None;
        self.pending = None;
        self.hist_n = 0;
        self.hist_i = 0;
        self.rest_frames = 0;
    }

    /// Analysis + smoothing of one frame. `dt`: seconds since the previous analysed frame.
    pub fn step(&mut self, px: &[u32], dt: f64, p: &Params) -> Out {
        let t = self.analyze(px, p);
        self.smooth(&t, dt, p)
    }

    fn update_border(&mut self, px: &[u32]) {
        let mut row_max = [0u32; H];
        let mut col_max = [0u32; W];
        for (y, row) in px.chunks_exact(W).take(H).enumerate() {
            for (x, &v) in row.iter().enumerate() {
                let m = ((v >> 16) & 255).max((v >> 8) & 255).max(v & 255);
                row_max[y] = row_max[y].max(m);
                col_max[x] = col_max[x].max(m);
            }
        }
        let bar = |m: &&u32| **m < BORDER_THRESHOLD;
        let top = row_max.iter().take_while(bar).count();
        if top == H {
            return; // all black: unknown, keep the current border
        }
        let bottom = row_max.iter().rev().take_while(bar).count();
        let left = col_max.iter().take_while(bar).count();
        let right = col_max.iter().rev().take_while(bar).count();
        let cand = (left.min(right).min(MAX_BAND_W), top.min(bottom).min(MAX_BAND_H));
        if cand == self.band {
            self.cand_frames = 0;
            return;
        }
        if cand == self.cand && self.cand_frames > 0 {
            self.cand_frames += 1;
        } else {
            self.cand = cand;
            self.cand_frames = 1;
        }
        if self.cand_frames >= BORDER_FRAMES {
            self.band = cand;
            self.cand_frames = 0;
        }
    }

    /// Static-cell (HUD) mask. Judged only at confirmed screen changes (at least SCENE_SHARE of the cells differ
    /// from the snapshot, two frames in a row), so it never changes between them: a cell that sat through the
    /// change gains a point, one that changed loses one. A static screen (desktop, paused video) has no screen
    /// changes, so nothing is ever masked there.
    fn update_hud(&mut self, px: &[u32]) {
        let px = &px[..W * H];
        if !self.hud_init {
            self.hud_snap.copy_from_slice(px);
            self.hud_init = true;
            return;
        }
        let changed = px.iter().zip(&self.hud_snap).filter(|(&a, &b)| cell_changed(a, b)).count();
        if (changed as f64) < SCENE_SHARE * (W * H) as f64 {
            self.hud_pending = false;
            return;
        }
        if !self.hud_pending {
            self.hud_pending = true; // confirm on the next frame
            return;
        }
        self.hud_pending = false;
        let mut masked = 0;
        for ((s, &v), &old) in self.hud_score.iter_mut().zip(px).zip(&self.hud_snap) {
            *s = if cell_changed(v, old) { s.saturating_sub(1) } else { (*s + 1).min(HUD_SCORE_MAX) };
            masked += u32::from(*s >= HUD_SCORE);
        }
        self.hud_cells = masked;
        self.hud_snap.copy_from_slice(px);
    }

    /// The raw target of one frame (steps 1-5). px: 0x??RRGGBB pixels, W*H.
    pub fn analyze(&mut self, px: &[u32], p: &Params) -> Target {
        self.before = (self.winner, self.held, self.dark);
        if px.len() < W * H {
            return self.held_target([0.0; 3]);
        }
        self.update_border(px);
        self.update_hud(px);

        // Edge ring: outer 20% of the content box, without static (HUD) cells. Too few live ring cells: all
        // live cells of the box; too few of those: the plain ring.
        let (bw, bh) = self.band;
        let (x0, x1, y0, y1) = (bw, W - bw, bh, H - bh);
        let bx = ((x1 - x0) as f64 * 0.2).round_ties_even() as usize;
        let by = ((y1 - y0) as f64 * 0.2).round_ties_even() as usize;
        let ring = |x: usize, y: usize| y < y0 + by || y >= y1 - by || x < x0 + bx || x >= x1 - bx;
        let live = |i: usize| self.hud_score[i] < HUD_SCORE;
        let (mut live_ring, mut live_box) = (0u32, 0u32);
        if self.hud_cells > 0 {
            for y in y0..y1 {
                for x in x0..x1 {
                    if live(y * W + x) {
                        live_box += 1;
                        live_ring += u32::from(ring(x, y));
                    }
                }
            }
        }
        let source = if self.hud_cells == 0 || live_ring >= MIN_LIVE {
            Source::Ring
        } else if live_box >= MIN_LIVE {
            Source::Live
        } else {
            Source::Plain
        };
        let mut acc = Acc::new();
        for y in y0..y1 {
            for x in x0..x1 {
                let i = y * W + x;
                let take = match source {
                    Source::Ring => ring(x, y) && live(i),
                    Source::Live => live(i),
                    Source::Plain => ring(x, y),
                };
                if take {
                    acc.add(px[i], &self.lin);
                }
            }
        }
        self.source = source;
        self.ring_px = acc.n;
        let n = f64::from(acc.n.max(1));
        let mean = [acc.sr, acc.sg, acc.sb].map(|s| oetf(s / n).clamp(0.0, 1.0));
        let ve = mean[0].max(mean[1]).max(mean[2]);

        if self.dark {
            if ve > DARK_LEAVE {
                self.dark = false;
            }
        } else if ve < DARK_ENTER {
            self.dark = true;
        }
        if self.dark {
            return self.held_target(mean);
        }

        // Colour of interest: winning 45-degree hue window (sticky) plus the neutral pixels.
        let mut pool = [0.0f64; BINS];
        let mut best = 0;
        for j in 0..BINS {
            pool[j] = acc.bw[(j + BINS - 1) % BINS] + acc.bw[j] + acc.bw[(j + 1) % BINS];
            if pool[j] > pool[best] {
                best = j;
            }
        }
        let (mut cr, mut cg, mut cb, mut cw) = (acc.gr, acc.gg, acc.gb, acc.gw);
        if pool[best] > 0.0 {
            let j = match self.winner {
                Some(j0) if pool[j0] >= p.preset.sticky * pool[best] => j0,
                _ => best,
            };
            self.winner = Some(j);
            for k in [(j + BINS - 1) % BINS, j, (j + 1) % BINS] {
                cr += acc.br[k];
                cg += acc.bg[k];
                cb += acc.bb[k];
            }
            cw += pool[j];
        }
        if cw <= 0.0 {
            return self.held_target(mean);
        }
        // White-balance trim in linear light, encode, normalise to max channel 1.
        let mut c = [oetf(cr / cw * p.wb[0]), oetf(cg / cw * p.wb[1]), oetf(cb / cw * p.wb[2])];
        let m = c[0].max(c[1]).max(c[2]);
        if m <= 1e-6 {
            return self.held_target(mean);
        }
        for ch in &mut c {
            *ch /= m;
        }
        // Pop (= HyperHDR's HSV saturation gain), gated by chroma: below 0.10 none, full from 0.35.
        let chroma = 1.0 - c[0].min(c[1]).min(c[2]);
        let k = ((chroma - 0.10) / 0.25).clamp(0.0, 1.0);
        let pe = 1.0 + (p.pop - 1.0) * k;
        for ch in &mut c {
            *ch = (1.0 - (1.0 - *ch) * pe).clamp(0.0, 1.0);
        }
        self.held = c;
        let (h, s) = rgb_to_hs(c[0], c[1], c[2]);
        let bright = (1.0 + (p.bright_max - 1.0) * ve.powf(p.gamma)).clamp(1.0, p.bright_max);
        Target { c, h, s, bright, dark: false, mean }
    }

    /// Dark (or no usable color): hold the last chroma, brightness at the floor.
    fn held_target(&self, mean: [f64; 3]) -> Target {
        let c = self.held;
        let (h, s) = rgb_to_hs(c[0], c[1], c[2]);
        Target { c, h, s, bright: 1.0, dark: true, mean }
    }

    /// Steps 6-7: cut detector, spring, brightness cap.
    pub fn smooth(&mut self, t: &Target, dt: f64, p: &Params) -> Out {
        let pr = &p.preset;
        let cue = Cue(t.mean);
        let tv = [t.c[0], t.c[1], t.c[2], t.bright / 100.0];
        if !self.started {
            self.started = true;
            self.tgt = tv;
            self.x = tv;
            self.v = [0.0; 4];
            self.out_b = tv[3];
            self.prev = Some(cue);
            self.pending = None;
            self.rest_frames = 0;
            return self.output(false, false, false);
        }

        // Scene cut: a big jump relative to recent motion, confirmed when the next frame stays there.
        let prev = self.prev.unwrap_or(cue);
        let d = cue.dist(&prev);
        let (mut cut, mut eligible) = (false, true);
        let was_pending = self.pending.is_some();
        if let Some((cand, pre)) = self.pending.take() {
            if cue.dist(&cand) < pr.cut_min / 2.0 {
                cut = true;
            } else if cue.dist(&pre) < pr.cut_min / 2.0 {
                eligible = false; // a 1-frame flash, back to the old scene: not a new candidate
            }
        }
        let mean = if self.hist_n > 0 { self.hist[..self.hist_n].iter().sum::<f64>() / self.hist_n as f64 } else { 0.0 };
        if eligible && !cut && d >= pr.cut_min && d >= 3.0 * mean + 0.02 {
            self.pending = Some((cue, prev));
        }
        self.hist[self.hist_i] = d;
        self.hist_i = (self.hist_i + 1) % CUT_HISTORY;
        self.hist_n = (self.hist_n + 1).min(CUT_HISTORY);
        self.prev = Some(cue);

        // While a new candidate waits, the spring keeps the old target for that one frame and the analysis state
        // (winner, held chroma, dark) is rolled back: a 1-frame flash never reaches the strip or the next frames.
        // Never two frames in a row, so a fast ramp of candidates cannot freeze the light.
        if self.pending.is_none() || was_pending {
            self.tgt = tv;
        } else {
            (self.winner, self.held, self.dark) = self.before;
        }
        let cut = cut && pr.snap;
        if cut {
            self.x = self.tgt;
            self.v = [0.0; 4];
        } else {
            spring(&mut self.x, &mut self.v, &self.tgt, pr.k, pr.d, dt);
        }
        // Anti-flash: the emitted brightness moves at most brightCap per 30 fps frame (also after a cut snap);
        // scaled by dt so the rate is the same at other frame rates.
        let cap = pr.bright_cap / 100.0 * (dt.clamp(0.001, 0.1) * 30.0);
        self.out_b += (self.x[3] - self.out_b).clamp(-cap, cap);

        let at_rest = (0..4).all(|i| self.v[i].abs() < REST_V && (self.tgt[i] - self.x[i]).abs() < REST_X) && (self.x[3] - self.out_b).abs() < REST_X;
        self.rest_frames = if at_rest { self.rest_frames.saturating_add(1) } else { 0 };
        let moving = (0..4).any(|i| (self.tgt[i] - self.x[i]).abs() > MOVING_X) || (self.x[3] - self.out_b).abs() > MOVING_X;
        self.output(cut, self.rest_frames >= SETTLE_FRAMES, moving)
    }

    fn output(&self, cut: bool, settled: bool, moving: bool) -> Out {
        let (h, s) = rgb_to_hs(self.x[0].clamp(0.0, 1.0), self.x[1].clamp(0.0, 1.0), self.x[2].clamp(0.0, 1.0));
        Out { h, s, bright: (self.out_b * 100.0).clamp(1.0, 100.0), cut, settled, moving }
    }
}

pub fn clamp255(v: f64) -> u32 {
    let i = v.round_ties_even();
    if i < 0.0 {
        0
    } else if i > 255.0 {
        255
    } else {
        i as u32
    }
}

/// Packs to 0xRRGGBB; never returns 0 (the strip rejects rgb 0).
pub fn to_rgb(r: f64, g: f64, b: f64) -> u32 {
    let v = (clamp255(r) << 16) | (clamp255(g) << 8) | clamp255(b);
    v.max(1)
}

pub fn wrap360(h: f64) -> f64 {
    let h = h % 360.0;
    if h < 0.0 {
        h + 360.0
    } else {
        h
    }
}

pub fn hue_dist(a: i32, b: i32) -> i32 {
    let d = (a - b).abs() % 360;
    if d > 180 {
        360 - d
    } else {
        d
    }
}

/// r, g, b in 0..255 (any scale) -> hue degrees, saturation 0..1.
pub fn rgb_to_hs(r: f64, g: f64, b: f64) -> (f64, f64) {
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let c = mx - mn;
    let s = if mx > 0.0 { c / mx } else { 0.0 };
    if c <= 0.0 {
        return (0.0, s);
    }
    #[allow(clippy::float_cmp)] // exact: mx is one of r, g, b
    let h = if mx == r {
        60.0 * (((g - b) / c) % 6.0)
    } else if mx == g {
        60.0 * ((b - r) / c + 2.0)
    } else {
        60.0 * ((r - g) / c + 4.0)
    };
    (wrap360(h), s)
}

/// Hue (degrees) + saturation (0..1) at full value -> 0xRRGGBB.
pub fn hs_to_rgb(h: f64, s: f64) -> u32 {
    let c = s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = 1.0 - c;
    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    to_rgb((r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0)
}
