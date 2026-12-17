//! Wingsuit's look: the same dithered, iridescent halftone as the
//! on-screen glow (wingsuit-windows/src/glow.rs), drawn with GPUI quads,
//! and the app icon (the logo on white).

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
/// The logo's height in the app icon, as a share of the square's.
const ICON_LOGO: f32 = 0.58;

/// The app icon, `n` x `n` straight RGBA: the logo in #1C1C1C on a white
/// rounded square (macOS grid: the square fills 824/1024 of the canvas),
/// with the grid's soft drop shadow under it.
pub fn app_icon(n: usize) -> Vec<u8> {
    let s = n as f32;
    let mut rgba = vec![0u8; n * n * 4];
    let c = s / 2.0;
    let (inset, radius) = (s * 100.0 / 1024.0, s * 185.0 / 1024.0);
    let logo = crate::logo::coverage(n, n, c, c, (s - 2.0 * inset) * ICON_LOGO);
    // Apple's template shadow: 10 px down, soft, 30% black (at 1024).
    let (drop, blur) = (s * 10.0 / 1024.0, (s * 12.0 / 1024.0).max(0.5));
    let rounded = |fx: f32, fy: f32| {
        let qx = (fx - c).abs() - (c - inset - radius);
        let qy = (fy - c).abs() - (c - inset - radius);
        (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius
    };
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let a_bg = (0.5 - rounded(fx, fy)).clamp(0.0, 1.0);
            let t = (0.5 - rounded(fx, fy - drop) / (2.0 * blur)).clamp(0.0, 1.0);
            let a_shadow = 0.3 * t * t * (3.0 - 2.0 * t);
            let a = a_bg + a_shadow * (1.0 - a_bg);
            if a <= 0.0 {
                continue;
            }
            // The square's colour: white under the logo's #1C1C1C.
            let ink = logo[y * n + x];
            let v = 255.0 + (28.0 - 255.0) * ink;
            // Over the (black) shadow, straight alpha.
            let v = v * a_bg / a;
            let o = (y * n + x) * 4;
            rgba[o..o + 3].fill(v.round() as u8);
            rgba[o + 3] = (a * 255.0).round() as u8;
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
    fn app_icon_is_the_dark_logo_on_a_white_square() {
        let n = 64;
        let px = app_icon(n);
        let at = |x: usize, y: usize| &px[(y * n + x) * 4..(y * n + x) * 4 + 4];
        // The kite top's middle is the logo's ink, opaque.
        let ink = at(32, 26);
        assert!(ink[0] < 40 && ink[3] == 255, "{ink:?}");
        // White around the logo, inside the square.
        assert_eq!(at(n / 2, 9), &[255, 255, 255, 255]);
        assert_eq!(at(12, 32), &[255, 255, 255, 255]);
        // Transparent corners; the shadow only under the square.
        assert_eq!(at(0, 0)[3], 0);
        assert_eq!(at(n - 1, 0)[3], 0);
        assert!(at(n / 2, 58)[3] > 0 && at(n / 2, 58)[3] < 128, "shadow {:?}", at(n / 2, 58));
    }

    /// Development: `WINGSUIT_ICON_DIR=... cargo test -p wingsuit-app dump_app_icon -- --ignored`
    /// writes the app icon at 1024, 256, 64, 32 and 16 px as PNGs.
    #[test]
    #[ignore]
    fn dump_app_icon() {
        let dir = std::path::PathBuf::from(std::env::var("WINGSUIT_ICON_DIR").expect("WINGSUIT_ICON_DIR"));
        for n in [1024u32, 256, 64, 32, 16] {
            let file = std::fs::File::create(dir.join(format!("app-icon-{n}.png"))).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), n, n);
            enc.set_color(png::ColorType::Rgba);
            enc.write_header().unwrap().write_image_data(&app_icon(n as usize)).unwrap();
        }
    }
}