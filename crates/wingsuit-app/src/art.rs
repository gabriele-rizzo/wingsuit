//! Wingsuit's look: the same dithered, iridescent halftone as the
//! on-screen glow (wingsuit-windows/src/glow.rs), drawn with GPUI quads.

use std::sync::OnceLock;
use std::time::Instant;

use gpui_kit::*;

/// Iridescent palette, the glow's (violet, blue, cyan, green, orange, pink).
const PALETTE: [(f32, f32, f32); 6] = [
    (139.0, 92.0, 246.0),
    (59.0, 130.0, 246.0),
    (34.0, 211.0, 238.0),
    (52.0, 211.0, 153.0),
    (251.0, 146.0, 60.0),
    (236.0, 72.0, 153.0),
];

fn palette(h: f32) -> (f32, f32, f32) {
    let h = h.rem_euclid(1.0) * PALETTE.len() as f32;
    let i = h.floor() as usize % PALETTE.len();
    let j = (i + 1) % PALETTE.len();
    let t = h - h.floor();
    let t = t * t * (3.0 - 2.0 * t);
    let (a, b) = (PALETTE[i], PALETTE[j]);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

/// Per-cell hash in 0..1, for the dither.
fn hash(x: i32, y: i32) -> f32 {
    let mut h = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    (h ^ (h >> 16)) as f32 / u32::MAX as f32
}

/// Seconds since the app started (drives every animation).
pub fn now() -> f32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// A halftone aura rising from the bottom edge of its box: big bright dots
/// at the bottom centre thinning out upwards, slowly shimmering through the
/// palette. Fill the box with it (absolute, inset 0) behind the content.
pub fn aura() -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
            let t = now();
            let (x0, y0) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let cell = 6.0f32;
            let (cols, rows) = ((w / cell).ceil() as i32, (h / cell).ceil() as i32);
            for gy in 0..rows {
                // Height above the bottom, 0..1 of the box.
                let up = 1.0 - (gy as f32 + 0.5) * cell / h;
                if up > 0.62 {
                    continue;
                }
                for gx in 0..cols {
                    let u = (gx as f32 + 0.5) * cell / w; // 0..1 across
                    let dx = (u - 0.5) / 0.40;
                    if dx.abs() >= 1.0 {
                        continue;
                    }
                    // A soft dome, its top line breathing like a slow wave.
                    let crest = 0.30 + 0.035 * (u * 7.0 + t * 0.6).sin() + 0.02 * (u * 15.0 - t * 0.9).sin();
                    let dome = (1.0 - dx * dx).sqrt() * crest;
                    let mut i = ((dome - up) / dome.max(0.01)).clamp(0.0, 1.0);
                    // Fade out towards the sides as well as upwards.
                    i *= 1.0 - dx * dx * dx * dx;
                    i = i * i * (3.0 - 2.0 * i);
                    // Dither: cells near the edge of the dome flicker in and out.
                    let n = hash(gx, gy);
                    if i < 0.04 || n > i * 1.6 {
                        continue;
                    }
                    let r = cell * 0.42 * (0.25 + 0.75 * i) * (0.8 + 0.2 * n);
                    let hue = u * 0.55 + up * 0.35 + t * 0.03;
                    let (cr, cg, cb) = palette(hue);
                    let a = (0.12 + 0.7 * i).min(0.85);
                    let cx = x0 + (gx as f32 + 0.5) * cell;
                    let cy = y0 + (gy as f32 + 0.5) * cell;
                    let color = Rgba { r: cr / 255.0, g: cg / 255.0, b: cb / 255.0, a };
                    window.paint_quad(fill(Bounds::new(point(px(cx - r), px(cy - r)), size(px(2.0 * r), px(2.0 * r))), color).corner_radii(px(r)));
                }
            }
        },
    )
    .size_full()
}