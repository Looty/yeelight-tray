# Ambient color algorithm (research synthesis)

This is the design record, written against an earlier version of the glow engine: "today" and "current" refer to that version. The implementation is `src/color.rs`. The proposed `--mode`, `--pop`, `--gamma`, `--wb` and `--bright-max` flags became keys in `yeelight-tray.ini` (see the README), and the `--calib` mode was not built.

## Recommended algorithm
Each step is tagged by provenance: [code] means read in Hyperion.ng, HyperHDR, Prismatik or Luciferin source; [patent] means Philips patent text only (no shipped Ambilight or Hue Sync algorithm was found); [ours] means our own adaptation or numbers. Grid is W=64, H=36. BuildRing gives bx=13, by=7, so the ring has 1468 px.

STEP 0. Precompute (once)
- LIN[256] is the sRGB EOTF: v=i/255; lin = v<=0.04045 ? v/12.92 : ((v+0.055)/1.055)^2.4. [code: HyperHDR ImageColorAveraging]
- OETF(x) is the inverse: x<=0.0031308 ? 12.92x : 1.055x^(1/2.4)-0.055.
- A ring-index table per border state (see step 1), cached in a dictionary keyed by (bandW,bandH).

STEP 1. Black-border (letterbox/pillarbox) crop [code defaults: Hyperion BlackBorderProcessor threshold 5%, borderFrameCnt 50; adaptation ours]
- rowMax[y] = max over x of max(R,G,B) as bytes. Count leading rows from the top with rowMax < 13 (5% of 255), and the same from the bottom. Do the same for columns.
- Assume symmetric bars: bandH = min(top,bottom), clamped to <=11; bandW = min(left,right), clamped to <=19.
- If every row is below threshold (an all-black frame), the state is 'unknown': keep the current border.
- Adopt a candidate (bandW,bandH) only after the identical candidate has been seen for 50 consecutive frames (1.7 s at 30 fps).
- Ring = outer 20% of the content box [bandW..W-bandW) x [bandH..H-bandH), with bx=round(0.2*boxW) and by=round(0.2*boxH).
- Why it matters for us: black pixels carry hue weight 0.005, so bars barely move the hue, but they dilute brightness. On a 2.39:1 movie the bars are about 4.6 of 36 rows, so about 640 of 1468 ring px are black and the brightness drops by about 44%.

STEP 2. One pass over the ring: colour-of-interest pick in linear light
Per pixel, with bytes R,G,B and encoded values r=R/255 etc.:
- mx=max(r,g,b); mn=min(r,g,b); s = mx>0 ? (mx-mn)/mx : 0.
- w = s*s*mx + 0.005. This is the existing weight; it is the patent's 'W(chromaticity, luminance)' option. [patent US7894000]
- lr,lg,lb = LIN[R],LIN[G],LIN[B].
- Unweighted sums for brightness: SR+=lr; SG+=lg; SB+=lb.
- If s>=0.15 and mx>=0.08 (a chromatic pixel):
  - h = HSV hue in degrees from encoded r,g,b (sextant formula, no atan2).
  - j = floor(h/15), giving 24 bins.
  - binW[j]+=w; binR[j]+=w*lr; binG[j]+=w*lg; binB[j]+=w*lb.
- Otherwise (neutral): gW+=w; gR+=w*lr; gG+=w*lg; gB+=w*lb.

After the pass:
- Pool the bins: P[j] = binW[j-1]+binW[j]+binW[j+1], circular (a 45-degree window). The neighbourhood pooling idea comes from Material Score's 30-degree hue neighbourhood. [code: material-color-utilities score.ts]
- jStar = argmax P.
- Stickiness [ours]: if the previous winner j0 has P[j0] >= 0.8*P[jStar], keep j0. This stops mode flips between near-equal bins.
- Colour of interest [patent 'COI / true dominant colour': average only the pixels assigned to the winning bin]:
  - CL = (sum over j0-1..j0+1 of binRGB + gRGB) / (P[j0] + gW).
  - Neutral pixels still pull toward white when the chromatic winner is weak, exactly as today. Chromatic pixels of OTHER hues are excluded, so red+blue gives red or blue, never magenta.
  - With no chromatic pixels, CL = neutral mean, which gives white.
- White-balance trim [code: HyperHDR applies temperature in linear RGB before re-encode]: CL *= (wbR,wbG,wbB). Default (1,1,1).
- Encode and normalise: c = OETF(CL); c /= max(c). This is the chroma, with max channel = 1.

STEP 3. Saturation gain
- Keep the existing POP, because it is mathematically HyperHDR's saturationGain. With max=1, r'=1-(1-r)*pop is exactly S_hsv' = min(1, S*pop). [code: HyperHDR InfiniteProcessing, HSV S*=saturationGain]
- Keep the chroma gate k = clamp((S-0.10)/0.25, 0, 1); pop_eff = 1+(POP-1)*k. This is ours, and it protects near-grey content.
- Reference point: Hyperion+Yeelight's default gamma 2.2 acts on saturation as S'=1-(1-S)^2.2. At S=0.3 that gives 0.54; POP 1.7 gives 0.47. So our current boost is in the same range as the reference.
- Do NOT also apply a per-channel output gamma to c. On a max-normalised colour, per-channel gamma is purely another saturation curve (S'=1-(1-S)^g), so it would stack with POP.
- Output: raw target H,S from c.

STEP 4. Brightness = V of the whole-ring linear mean (Hyperion's Yeelight rule), with a gamma, not luma^0.55
- Ve = OETF(max(SR,SG,SB)/N), where N = ring pixel count.
- bright_raw = 1 + (briMax-1) * Ve^gB.
- Defaults: gB=1.5 (HyperHDR's default 'additional' gamma on encoded values) and briMax=100.
- [code: Hyperion LedDeviceYeelight sends bright = max(R,G,B)*100/255 after a gamma-2.2 pipeline; brightnessMin 1]
- Why V and not luma: the bulb at hue=blue and bright 100 already emits the low luminance of blue. Using luma double-dims saturated scenes: pure blue gives 24% today, and 100% under the reference.
- Brightness uses the WHOLE ring, not the COI pixels. That is the patent's 'darkness support (b)': hue from the coloured minority, level from the whole scene. Today's code already uses the whole ring; the change is linear-light V plus the exponent.
- Mid-grey 128 now maps to 35% (today 69%). Calibrate this; see the end of this step list.

STEP 5. Dark-scene hysteresis [patent US7859595: T1=0.05, T2=0.08 relative intensity; mapping onto Ve is ours]
- Enter DARK when Ve<0.05; leave only when Ve>0.08.
- In DARK: freeze the chroma target (hold the last hue and sat), and set the brightness target to floorBright (1). Never set_power off; keep the rule that rgb 0 is never sent.
- This replaces today's `m<0.004 -> keep previous` and prevents hue chatter in near-black content. At Ve=0.05, gB=1.5 already gives bright about 1.1, so the main effect is freezing the hue.

STEP 6. Scene-cut detector (adaptive frame difference) [pattern: PySceneDetect AdaptiveDetector; the defaults 3.0 / 15 are from memory, unverified; numbers ours]
- p = (S*cos H, S*sin H) of the raw target.
- d_t = max(|p_t - p_{t-1}|, |Ve_t - Ve_{t-1}|).
- CUT candidate if d_t >= cutMin AND d_t >= 3.0*mean(d over the previous 15 frames) + 0.02.
- Confirm on the next frame: if |target_{t+1} - target_t| < cutMin/2, it is a cut. This adds 33 ms and rejects 1-frame flashes.
- None of the ambient references we read has a cut detector. The closest are boblight autospeed, HyperHDR's Exponential interpolator (stronger k for big diffs) and Philips' rate-adaptive extraction. On a confirmed cut, snap (step 7).

STEP 7. Smoothing: HyperHDR HybridRgb spring on the chroma vector c (3 values) and on brightness (1 value)
- [code: InfiniteHybridRgbInterpolator: acc = k*(tgt-x) - d*v; v+=acc*dt; x+=v*dt (semi-implicit Euler); snap when |diff|<1.4e-4 and |v|<5e-4]
- Run 4 substeps per 30 fps frame (dt_sub = frameDt/4, frameDt clamped to <=0.1 s). One step is unstable at k=1000; four substeps are stable for all presets (simulated).
- d = 2*1.06*sqrt(k), keeping HyperHDR's 150/26 damping ratio of about 1.06, so there is no overshoot.
- On a confirmed cut: x = target, v = 0 for chroma and brightness, and send with cutFadeMs (the bulb does the fade).
- Anti-flash [inspired by HyperHDR y_limit=0.03 per 20 ms tick in its YUV/Hybrid modes, about 1.5 full-scale per second]: cap |Δbright| per frame at brightCap, which also applies after a cut snap.
- Derive outputs from the filtered state: H,S = RgbToHs(x_c) and bright = x_b.
- Store them into the existing hueU/sat/bri, which the Claude-status 'finished' flow reads.
- Trade-off, stated: smoothing in RGB (what every reference does) desaturates mid-transition between complementary hues, for example red to cyan passes near white. Today's circular-hue filter does not. Cuts snap, so this is only visible on slow complementary drifts. If that is disliked, keep the spring but run it on (H unwrapped, S): same constants, no other change.

STEP 8. Send policy (keep the current structure)
- set_hsv when (HueDist >= dzHue AND max(S,sentS) >= 15) OR |ΔS| >= dzSat.
- set_bright when |Δbright| >= dzBri.
- Fade = max(30, 2*frameMs) = 67 ms normally. Hyperion's Yeelight driver default transTime is 40 ms, minimum 30.
- Fade = cutFadeMs on a cut, and 800 ms on the first send or on resume.
- Settle flush [ours]: when the spring has been at rest for 5 frames and the output differs from what was sent by >=1 unit, send once more, so the dead zone never leaves the light parked up to 6 degrees off.
- Keep the 20 s keepalive.

STEP 9. Calibration (the device response is UNVERIFIED)
- Nothing found says whether Yeelight's set_bright is linear or perceptual, or what white point set_hsv S=0 uses.
- Add a `--calib` mode that cycles full-screen grey at 0/10/25/50/75/100% and pure white.
- Tune gB until the strip's brightness steps look proportional to the screen's. 1.0 is brighter, and 0.55 on luma is today's look.
- Tune wbR/G/B until white looks neutral against the wall. Do it by eye, as Ambilight 'Wall colour' and Govee calibration do.
- FastLED TypicalLEDStrip (1.00, 0.69, 0.94) is only a starting guess if white looks green.

SELF-TEST CHANGES
- 'gray -> white' still holds (S=0), but its brightness becomes 35, not 69.
- 'white -> bright 100' holds.
- 'black -> keep previous, bright 1' holds via DARK.
- 'blue band' still gives blue (linear averaging strengthens it).
- New tests: 50/50 red+blue ring gives FF0000 or 0000FF, not magenta; pure blue gives bright 100; a letterboxed frame with bars <13 adopts the border after 50 frames and not before; a 1-frame white flash does not trigger a cut.

## Modes
The names follow Hue Sync intensity levels (Subtle, Moderate, High, Intense); the Ambilight analogues are Relax, Standard, Vivid and Game. Hue Sync's and Ambilight's internal numbers were NOT found, so every number below is ours. The anchors are cited.
- Moderate: HyperHDR's shipped spring (150/26).
- Subtle: close to today's One-Euro at rest (minCutoff 0.5 Hz, tau about 318 ms).
- Firefly Luciferin's recommended EMA of 0.20 at 60 Hz is tau about 75 ms, between High and Intense.
- LumaSync alphas are 0.15 / 0.35 / 0.60; its update rate is unknown, so they are not converted.
- Hyperion linear is 150 ms.
- Response times below are t63/t95, simulated at 30 fps with 4 substeps.

SUBTLE ('Relax' / Nanoleaf 'Cinematic'):
- Spring: k=40, d=13.4 (367 / 833 ms).
- Colour: POP 1.2, gB 1.7.
- Cuts: cutMin 0.45, cutFadeMs 400.
- brightCap 3 per frame.
- Dead zone: hue 8, sat 8, bright 4.
- Stickiness 0.75.

MODERATE (default; 'Standard'; HyperHDR defaults):
- Spring: k=150, d=26 (200 / 433 ms).
- Colour: POP 1.5, gB 1.5.
- Cuts: cutMin 0.30, cutFadeMs 200.
- brightCap 5 per frame (≈ y_limit 0.03 per 20 ms).
- Dead zone: hue 6, sat 6, bright 3 (= today).
- Stickiness 0.8.

HIGH ('Vivid' / Nanoleaf 'Vivid'):
- Spring: k=400, d=42.4 (133 / 300 ms).
- Colour: POP 1.7 (today's default), gB 1.3.
- Cuts: cutMin 0.25, cutFadeMs 100.
- brightCap 10.
- Dead zone: hue 4, sat 4, bright 2.
- Stickiness 0.85.

INTENSE ('Game'):
- Spring: k=1000, d=67 (67 / 200 ms).
- Colour: POP 2.0, gB 1.2.
- Cuts: cutMin 0.20, cutFadeMs 40 (Hyperion Yeelight transTime).
- brightCap off.
- Dead zone: hue 3, sat 3, bright 2.
- Stickiness 0.9.

Flags:
- `--mode subtle|moderate|high|intense`.
- `--pop N` still overrides POP (1-3).
- New `--gamma N` (gB), `--wb r,g,b` and `--bright-max N` (briMax).
- As in Hue Sync and WiZ, brightness stays a separate user control (briMax), not part of the preset. WiZ describes its intensity setting as speed plus brightness amplitude, which is why gB is in the preset.

## Changes vs current
- Priority 1, brightness. Today: luma of sRGB-encoded values, then 1+99*lum^0.55. Change to the V (max channel) of the whole-ring LINEAR mean, re-encoded, then ^gB with gB=1.5. This matches Hyperion's Yeelight driver (bright = max channel after a gamma-2.2 pipeline) and HyperHDR (linear mean, encode, gamma 1.5). Effects: mid-grey goes from 69% to 35%, pure blue from 24% to 100%, and dark scenes stay dark. It needs the grey-ramp calibration because the strip's set_bright curve is unknown.
- Priority 2, black-border crop. New: detect letterbox and pillarbox bars with a <13/255 row/column max, symmetric, adopted after 50 stable frames (Hyperion defaults), and build the ring inside the content box. Today, bars barely move the hue (weight 0.005) but cut brightness by about 44% on 2.39:1 movies.
- Priority 3, dominant colour. Keep the s^2*v+0.005 weights, but average only the winning 45-degree hue window plus the neutral pixels, in linear light. This is the patent's colour of interest, done in one pass with 24 bins, plus incumbent stickiness 0.8. It removes red+blue giving magenta, and the existing gray-to-white and blue-band behaviour is kept.
- Keep POP (it equals HyperHDR's HSV saturationGain) and its 0.10-0.35 chroma gate. Default now comes from the preset (Moderate 1.5, High 1.7 = today). `--pop` still overrides. Do not add a per-channel output gamma on top: with brightness sent separately, that would just be a second saturation boost.
- Replace the three One-Euro filters with a HyperHDR spring (k=150, d=26 by default, 4 substeps per frame) on the normalised chroma RGB and on brightness. Derive H/S from the filtered RGB and write the results back into hueU/sat/bri, which the Claude 'finished' start_cf reads. The hue-unwrap code goes away. Trade-off: slow complementary drifts pass near white, as on every RGB-smoothing reference.
- Add an explicit scene-cut detector: adaptive threshold (>= cutMin and >= 3x the mean of the last 15 frame differences), confirmed on the next frame. On a cut, snap the spring and send with a preset fade of 40-400 ms. One-Euro's beta only approximated this, with derivative lag.
- Add dark-scene hysteresis (enter below Ve 0.05, leave above 0.08, per Philips US7859595): freeze the hue and set brightness to 1. It replaces `m<0.004 return false`. Still never set_power, and rgb 0 is still never sent.
- Dead zone: keep the logic, make the thresholds preset values (Moderate = today's 6/6/3), and add a one-shot settle flush when the spring is at rest so the light does not park off-target.
- Add a white-balance trim (linear per-channel gains, default 1,1,1) and a brightness max, both calibrated with a new `--calib` grey/white cycle.
- Add the presets subtle, moderate, high and intense (`--mode`), plus the flags `--gamma`, `--wb` and `--bright-max`.
- Self-test updates: gray -> white now expects bright 35 (was 69). New tests: red/blue split is not magenta; pure blue gives bright 100; letterbox adopted only after 50 frames; a 1-frame flash is not a cut.

## CPU cost
These are estimates; they were not measured.
- Ring pass: 1468 px per frame (BuildRing gives bx=13, by=7). Per pixel: 3 LUT lookups, max/min, one divide, about 10 accumulations, and a sextant hue formula with no trig, only for chromatic pixels. That is about 50-80k simple operations per frame, roughly 20-60 µs per frame at 30 fps.
- Border scan: at most 2304 byte-max operations, about 10 µs. Rings are rebuilt only when the border changes (cached per border state).
- Bin pooling and argmax: 24 bins, negligible.
- Spring: 4 substeps x 4 values per frame, negligible.
- Cut detector: one 15-entry ring buffer.
- Memory: 24x4 doubles plus a 256-entry LUT.
- No GPU and no extra allocations per frame: reuse the arrays and clear the bins in place.
- This is far below the GDI StretchBlt capture. Compare it against the `capture_ms` value in the tray's stats log line (every 60 s); capture should stay the dominant cost by about two orders of magnitude.
- Network: sends/s stays bounded by the dead zone. Music mode has no rate limit, but at rest the spring plus dead zone sends nothing except the 20 s keepalive.
- Avoid k-means (Hyperion dominant_advanced: iterative, black-seeded, picks black on dark rings) and exact-colour histograms (Hyperion dominant_color: 24-bit map, unstable). The 24-bin window gives the dominant-colour behaviour at one pass.

## Sources
- Hyperion.ng Yeelight driver (bright=max channel, transTime 40 ms, brightnessMin 1): https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/leddevice/dev_net/LedDeviceYeelight.cpp and https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/leddevice/schemas/schema-yeelight.json
- Hyperion.ng colour reduction modes (mean, mean_squared, dominant, k-means): https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/hyperion/ImageToLedsMap.cpp and https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/hyperion/schema/schema-color.json
- Hyperion.ng gamma 2.2, backlight floor, on/off hysteresis: https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/utils/RgbTransform.cpp and https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/utils/OkhsvTransform.cpp
- Hyperion.ng smoothing (linear 150 ms at 25 Hz): https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/hyperion/LinearColorSmoothing.cpp and https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/hyperion/schema/schema-smoothing.json
- Hyperion.ng black-border defaults (threshold 5, borderFrameCnt 50): https://github.com/hyperion-project/hyperion.ng/blob/master/libsrc/hyperion/schema/schema-blackborderdetector.json and https://github.com/hyperion-project/hyperion.ng/blob/master/settings/hyperion.settings.json.default
- HyperHDR linear-light averaging: https://github.com/awawa-dev/HyperHDR/blob/master/sources/base/ImageColorAveraging.cpp
- HyperHDR processing order (WB in linear, gamma 1.5 schema default, HSV saturationGain): https://github.com/awawa-dev/HyperHDR/blob/master/sources/infinite-color-engine/InfiniteProcessing.cpp and https://github.com/awawa-dev/HyperHDR/blob/master/sources/base/schema/schema-color.json
- HyperHDR spring smoother (stiffness 150, damping 26 schema; code fallback 200/26; y_limit 0.03): https://github.com/awawa-dev/HyperHDR/blob/master/sources/infinite-color-engine/InfiniteHybridRgbInterpolator.cpp , https://github.com/awawa-dev/HyperHDR/blob/master/sources/infinite-color-engine/InfiniteSmoothing.cpp , https://github.com/awawa-dev/HyperHDR/blob/master/sources/base/schema/schema-smoothing.json
- Prismatik/Lightpack (over-brighten cap, device gamma 2.0, minimum luminosity): https://github.com/psieg/Lightpack/blob/master/Software/src/SettingsDefaults.hpp and https://github.com/psieg/Lightpack/blob/master/Software/math/PrismatikMath.cpp
- boblight (autospeed change-driven catch-up, speed-based smoothing): https://github.com/vdr-projects/boblight/blob/master/src/lib/boblight_client.cpp
- Firefly Luciferin (EMA presets 0.35/0.30/0.25/0.20 default, gamma 2.2): https://github.com/sblantipodi/firefly_luciferin/blob/master/src/main/java/org/dpsoftware/config/Enums.java and https://github.com/sblantipodi/firefly_luciferin/wiki/Smoothing-color-transitions
- Philips patent US7894000 (dominant colour by mode/weighted mean, colour of interest, darkness/colour support; patent, not confirmed shipped): https://patents.google.com/patent/US7894000
- Philips patent US7859595 (dark on/off hysteresis T1=0.05, T2=0.08): https://patents.google.com/patent/US7859595
- Philips jointSPACE Ambilight API (measured -> processed, spatial and temporal smoothing; the only shipped-product description found): https://jointspace.sourceforge.net/projectdata/documentation/jasonApi/1/doc/API-ambilight.html
- Hue Sync intensity levels (reviewer description only, no algorithm): https://www.macrumors.com/review/philips-hue-play-hdmi-sync-box
- WiZ sync intensity = speed + brightness amplitude (sibling brand, not Hue): https://faq.wizconnected.com/hc/en/7-wiz-v2/faq/1077-how-do-i-adjust-the-sync-effects
- Material Color Utilities Score (hue-neighbourhood pooling): https://raw.githubusercontent.com/material-foundation/material-color-utilities/main/typescript/score/score.ts
- PySceneDetect adaptive detector pattern: https://scenedetect.com/api
- FastLED colour-correction presets (white-balance starting guess): https://raw.githubusercontent.com/FastLED/FastLED/master/src/color.h
- One Euro filter (current smoother): https://gery.casiez.net/1euro/
- The algorithm is implemented in the yeelight-tray repo (src/color.rs).
