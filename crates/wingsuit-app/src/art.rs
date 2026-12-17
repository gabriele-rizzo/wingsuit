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
/// The app icon, `n` x `n` straight RGBA: the menu-bar dot with the glow's
/// iridescent halftone around it, on a dark rounded square (macOS grid:
/// the square fills 824/1024 of the canvas).
pub fn app_icon(n: usize) -> Vec<u8> {
    let s = n as f32;
    let mut rgba = vec![0u8; n * n * 4];
    let c = s / 2.0;
    let (inset, radius) = (s * 100.0 / 1024.0, s * 185.0 / 1024.0);
    let cell = (s / 34.0).max(1.0);
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Rounded square.
            let qx = (fx - c).abs() - (c - inset - radius);
            let qy = (fy - c).abs() - (c - inset - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius;
            let a_bg = (0.5 - outside).clamp(0.0, 1.0);
            if a_bg <= 0.0 {
                continue;
            }
            let (mut r, mut g, mut b) = (6.0f32, 6.0f32, 8.0f32);
            // Halftone ring: per-cell dot size from a halo around the centre.
            let (gx, gy) = ((fx / cell).floor(), (fy / cell).floor());
            let (px, py) = ((gx + 0.5) * cell, (gy + 0.5) * cell);
            let (dx, dy) = (px - c, py - c);
            let d = (dx * dx + dy * dy).sqrt() / s;
            let halo = (-((d - 0.27) / 0.075).powi(2)).exp();
            let angle = dy.atan2(dx) / std::f32::consts::TAU;
            let wave = 0.7 + 0.3 * ((angle * 3.0) * std::f32::consts::TAU).sin();
            let i = (halo * wave * (0.85 + 0.3 * hash(gx as i32, gy as i32))).min(1.0);
            if i > 0.08 {
                let dot_r = cell * 0.5 * 0.9 * i.sqrt();
                let dd = ((fx - px).powi(2) + (fy - py).powi(2)).sqrt();
                let cov = (dot_r - dd + 0.5).clamp(0.0, 1.0) * (0.55 + 0.45 * i);
                let col = palette(angle + 0.1);
                r += (col.0 - r) * cov;
                g += (col.1 - g) * cov;
                b += (col.2 - b) * cov;
            }
            // The white dot.
            let dc = ((fx - c).powi(2) + (fy - c).powi(2)).sqrt();
            let cov = (s * 0.165 - dc + 0.5).clamp(0.0, 1.0);
            r += (250.0 - r) * cov;
            g += (250.0 - g) * cov;
            b += (250.0 - b) * cov;
            let o = (y * n + x) * 4;
            rgba[o] = r.round() as u8;
            rgba[o + 1] = g.round() as u8;
            rgba[o + 2] = b.round() as u8;
            rgba[o + 3] = (a_bg * 255.0).round() as u8;
        }
    }
    rgba
}

/// `wingsuit-app --write-iconset <dir>`: the icon at every size macOS's
/// `iconutil` wants, as PNGs (used by scripts/bundle-macos.sh).
pub fn write_iconset(dir: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    for size in [16u32, 32, 128, 256, 512] {
        for (scale, suffix) in [(1u32, ""), (2, "@2x")] {
            let n = size * scale;
            let file = std::fs::File::create(dir.join(format!("icon_{size}x{size}{suffix}.png")))?;
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), n, n);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()?.write_image_data(&app_icon(n as usize))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // (Not `super::*`: gpui's `test` macro would shadow the built-in one.)
    use super::app_icon;

    #[test]
    fn app_icon_has_a_white_centre_and_clear_corners() {
        let n = 64;
        let px = app_icon(n);
        let at = |x: usize, y: usize| &px[(y * n + x) * 4..(y * n + x) * 4 + 4];
        assert_eq!(at(32, 32), &[250, 250, 250, 255]);
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(n / 2, 8)[3], 255, "inside the square");
    }
}
