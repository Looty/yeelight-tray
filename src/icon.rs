//! Tray icon pixels, drawn at runtime (pure: no Win32), 4x4 supersampled.

use crate::ctl::IconKind;

/// Straight-alpha color of the icon at (u, v) in 0..1.
fn sample(kind: IconKind, u: f32, v: f32) -> [f32; 4] {
    let d = ((u - 0.5).powi(2) + (v - 0.5).powi(2)).sqrt();
    let rgb = |c: u32| [((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0];
    const R: f32 = 0.46; // outer radius
    const EDGE: f32 = 0.085; // outline width
    match kind {
        IconKind::Color(_) | IconKind::Off if d <= R => {
            let base = if let IconKind::Color(c) = kind { rgb(c) } else { [0.55, 0.55, 0.55] };
            if d > R - EDGE {
                // darker outline: readable on light and dark taskbars
                [base[0] * 0.45, base[1] * 0.45, base[2] * 0.45, 1.0]
            } else {
                [base[0], base[1], base[2], 1.0]
            }
        }
        IconKind::Waiting if (R - 0.15..=R).contains(&d) => [0.62, 0.62, 0.62, 1.0],
        IconKind::Paused if d <= R => {
            // dim disc with two light bars
            let bar = (0.36..=0.64).contains(&v) && ((0.33..=0.45).contains(&u) || (0.55..=0.67).contains(&u));
            if bar {
                [0.95, 0.95, 0.95, 1.0]
            } else {
                [0.30, 0.30, 0.30, 0.85]
            }
        }
        _ => [0.0; 4],
    }
}

/// `size` x `size` straight-alpha BGRA rows, top-down.
pub fn icon_pixels(kind: IconKind, size: i32) -> Vec<u8> {
    const SS: i32 = 4;
    let size = size.max(1);
    let mut out = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (x as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    let s = sample(kind, u, v);
                    r += s[0] * s[3];
                    g += s[1] * s[3];
                    b += s[2] * s[3];
                    a += s[3];
                }
            }
            let i = ((y * size + x) * 4) as usize;
            if a > 0.0 {
                // un-premultiply: icons take straight alpha
                out[i] = (b / a * 255.0 + 0.5) as u8;
                out[i + 1] = (g / a * 255.0 + 0.5) as u8;
                out[i + 2] = (r / a * 255.0 + 0.5) as u8;
                out[i + 3] = (a / (SS * SS) as f32 * 255.0 + 0.5) as u8;
            }
        }
    }
    out
}
