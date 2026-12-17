//! The activation glow: dithered, iridescent halftone dots around the screen
//! edges. It sweeps in from the edges when Wingsuit starts listening,
//! breathes while you talk, shimmers while it works, and fades away.
//!
//! Same look as the Windows glow (`wingsuit-windows/src/glow.rs`): the
//! intensity, palette and dither below are ported from it; keep them in step.
//! Drawn by the overlay host process (see [`crate::overlay`]).

use std::time::Duration;

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlowMode {
    Off,
    /// The user is talking: a calm breathing glow.
    Listening,
    /// Wingsuit is acting: a faster shimmer running around the edges.
    Working,
    /// Still listening for a follow-up: a faint, slow glow.
    Ready,
    /// One wave in from the edges ("Hey Wingsuit" was heard), then off by
    /// itself after [`RIPPLE`].
    Ripple,
}

/// How long a ripple takes to travel in and fade.
pub const RIPPLE: Duration = Duration::from_millis(950);

impl GlowMode {
    pub(crate) fn word(self) -> &'static str {
        match self {
            GlowMode::Off => "off",
            GlowMode::Listening => "listening",
            GlowMode::Working => "working",
            GlowMode::Ready => "ready",
            GlowMode::Ripple => "ripple",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => GlowMode::Off,
            "listening" => GlowMode::Listening,
            "working" => GlowMode::Working,
            "ready" => GlowMode::Ready,
            "ripple" => GlowMode::Ripple,
            _ => return None,
        })
    }
}

/// Handle to the glow (drawn by the overlay host). Dropping it fades it out.
pub struct Glow;

impl Glow {
    pub fn start() -> Result<Self> {
        crate::overlay::host_send("glow off")?;
        Ok(Glow)
    }

    pub fn set(&self, mode: GlowMode) {
        let _ = crate::overlay::host_send(&format!("glow {}", mode.word()));
    }
}

impl Drop for Glow {
    fn drop(&mut self) {
        let _ = crate::overlay::host_send("glow off");
    }
}

/// Iridescent palette, cycled around the screen.
const PALETTE: [(f32, f32, f32); 6] = [
    (139.0, 92.0, 246.0), // violet
    (59.0, 130.0, 246.0), // blue
    (34.0, 211.0, 238.0), // cyan
    (52.0, 211.0, 153.0), // green
    (251.0, 146.0, 60.0), // orange
    (236.0, 72.0, 153.0), // pink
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

/// Cheap per-cell hash in 0..1, for the dither.
fn hash(x: i32, y: i32) -> f32 {
    let mut h = (x as u32).wrapping_mul(374_761_393) ^ (y as u32).wrapping_mul(668_265_263);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    (h ^ (h >> 16)) as f32 / u32::MAX as f32
}

/// The glow's frame clock and blending between modes.
pub(crate) struct GlowState {
    pub mode: GlowMode,
    pub alpha: f32,
    energy: f32,
    activated_at: f64,
    /// When the running ripple started (seconds on the host clock).
    ripple_at: Option<f64>,
}

impl GlowState {
    pub fn new() -> Self {
        Self { mode: GlowMode::Off, alpha: 0.0, energy: 0.0, activated_at: 0.0, ripple_at: None }
    }

    pub fn set(&mut self, mode: GlowMode, now: f64) {
        if self.mode == GlowMode::Off && mode != GlowMode::Off && self.alpha <= 0.01 {
            self.activated_at = now;
        }
        if mode == GlowMode::Ripple {
            self.ripple_at = Some(now);
        }
        self.mode = mode;
    }

    /// Advance by `dt` seconds. Returns (alpha, sweep, energy, ripple
    /// progress 0..1 while one runs) to paint with.
    pub fn step(&mut self, dt: f32, now: f64) -> (f32, f32, f32, Option<f32>) {
        // A ripple ends by itself: hide at once (it has already faded).
        let ripple = match (self.mode, self.ripple_at) {
            (GlowMode::Ripple, Some(at)) if now - at < RIPPLE.as_secs_f64() => Some(((now - at) / RIPPLE.as_secs_f64()) as f32),
            (GlowMode::Ripple, _) => {
                self.mode = GlowMode::Off;
                self.ripple_at = None;
                self.alpha = 0.0;
                None
            }
            _ => None,
        };
        let target_alpha = match self.mode {
            GlowMode::Off => 0.0,
            GlowMode::Ripple => {
                self.alpha = 1.0;
                1.0
            }
            GlowMode::Ready => 0.4,
            _ => 1.0,
        };
        let speed = if self.mode == GlowMode::Off { 2.2 } else { 5.0 };
        // Ease (not linear) so Listening <-> Working <-> Ready blend smoothly.
        self.alpha += (target_alpha - self.alpha) * (1.0 - (-dt * speed * 1.6).exp());
        if (target_alpha - self.alpha).abs() < 0.004 {
            self.alpha = target_alpha;
        }
        let target_energy = if self.mode == GlowMode::Working { 1.0 } else { 0.0 };
        self.energy += (target_energy - self.energy) * (1.0 - (-dt * 3.0).exp());
        let sweep = (((now - self.activated_at) as f32) / 0.55).clamp(0.0, 1.0);
        (self.alpha, sweep, self.energy, ripple)
    }
}

/// Paints the halftone dots of one screen, in pixels.
pub(crate) struct Painter {
    /// Screen size, px.
    pub sw: i32,
    pub sh: i32,
    /// Glow depth from the edge, px.
    pub depth: f32,
    /// Halftone cell size, px.
    pub cell: i32,
    offsets: Vec<f32>,
}

/// One edge strip: where it is on the screen (px) and its pixels
/// (premultiplied ARGB, little-endian: B G R A in memory).
pub(crate) struct Strip {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub pixels: Vec<u32>,
}

impl Painter {
    /// A screen of `sw` x `sh` pixels at `scale` pixels per point.
    pub fn new(sw: i32, sh: i32, scale: f32) -> Self {
        let depth = (64.0 * scale).round();
        let cell = (6.0 * scale).round().max(4.0) as i32;
        let half = cell as f32 * 0.5;
        let mut offsets = vec![0.0f32; (cell * cell) as usize];
        for y in 0..cell {
            for x in 0..cell {
                let (dx, dy) = (x as f32 + 0.5 - half, y as f32 + 0.5 - half);
                offsets[(y * cell + x) as usize] = (dx * dx + dy * dy).sqrt();
            }
        }
        Self { sw, sh, depth, cell, offsets }
    }

    /// The four edge strips (top, bottom, left, right), in screen pixels with
    /// the origin at the top-left.
    pub fn strips(&self) -> Vec<Strip> {
        let t = self.depth as i32;
        let (sw, sh) = (self.sw, self.sh);
        [(0, 0, sw, t), (0, sh - t, sw, t), (0, t, t, sh - 2 * t), (sw - t, t, t, sh - 2 * t)]
            .into_iter()
            .map(|(x, y, w, h)| Strip { x, y, w, h, pixels: vec![0; (w.max(0) * h.max(0)) as usize] })
            .collect()
    }

    /// Intensity (0..1) of the glow at a screen point, and its position
    /// around the perimeter (0..1).
    fn intensity(&self, gx: f32, gy: f32, t: f32, sweep: f32, energy: f32, ripple: Option<f32>) -> (f32, f32) {
        let (w, h) = (self.sw as f32, self.sh as f32);
        let (dt, db, dl, dr) = (gy, h - 1.0 - gy, gx, w - 1.0 - gx);
        let d = dt.min(db).min(dl).min(dr);
        // Position along the perimeter (0..1), clockwise from the top-left.
        let p = 2.0 * (w + h);
        let u = if d == dt {
            gx / p
        } else if d == dr {
            (w + gy) / p
        } else if d == db {
            (w + h + (w - gx)) / p
        } else {
            (2.0 * w + h + (h - gy)) / p
        };
        let depth = self.depth;
        // A ripple: only at the top, centred, about a third of the screen wide
        // (it sits behind the live caption there). One band runs down from
        // the top edge, fading as it goes, with a faint wake behind it.
        if let Some(p) = ripple {
            let half_width = w * 0.17;
            let across = (gx - w / 2.0) / half_width;
            if across.abs() >= 1.6 {
                return (0.0, u);
            }
            let mask = (-across * across * 1.4).exp();
            let ease = 1.0 - (1.0 - p).powi(3);
            // Shallower towards its sides: a dome hanging from the top.
            let reach = depth * (1.0 - 0.35 * across.abs().min(1.0));
            let r = reach * (0.06 + 0.9 * ease);
            let fade = 1.0 - p * p;
            let band = (-((dt - r) / (depth * 0.34)).powi(2)).exp();
            let wake = if dt < r { 0.85 * (-dt / (depth * 0.5)).exp() * (1.0 - p * 0.7) } else { 0.0 };
            // Hue across the dome, like the tray icon's halo around its dot.
            return (((band * 1.25 + wake) * fade * mask).min(1.0), 0.5 + across * 0.18);
        }
        // Sweep in from the edges: the reachable depth grows, with a brighter front.
        let reach = depth * (0.25 + 0.75 * sweep);
        let front = if sweep < 1.0 { (-((d - reach) / (depth * 0.15)).powi(2)).exp() * (1.0 - sweep) * 0.8 } else { 0.0 };
        let falloff = (-d / (depth * 0.32)).exp() * if d < reach { 1.0 } else { (-(d - reach) / (depth * 0.08)).exp() };
        // Calm breathing that turns into running bands while working.
        let breathe = 0.78 + 0.22 * (t * 2.4 + u * std::f32::consts::TAU * 2.0).sin();
        let bands = 0.55 + 0.45 * ((u * 5.0 - t * 1.1) * std::f32::consts::TAU).sin();
        let wave = breathe * (1.0 - energy) + bands * energy;
        ((falloff * wave + front).min(1.0), u)
    }

    /// Paint one strip for time `t` (`ripple`: its progress while one runs).
    pub fn paint(&self, s: &mut Strip, t: f32, sweep: f32, energy: f32, ripple: Option<f32>) {
        let cell = self.cell;
        let half = cell as f32 * 0.5;
        let hue_shift = t * 0.05;
        // Per-cell radius and colour, aligned to a global grid so the strips meet seamlessly.
        let cx0 = s.x.div_euclid(cell);
        let cy0 = s.y.div_euclid(cell);
        let cx1 = (s.x + s.w - 1).div_euclid(cell);
        let cy1 = (s.y + s.h - 1).div_euclid(cell);
        let cols = (cx1 - cx0 + 1).max(0) as usize;
        let rows = (cy1 - cy0 + 1).max(0) as usize;
        let mut cells = vec![(0.0f32, 0u32); cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let (gcx, gcy) = (cx0 + c as i32, cy0 + r as i32);
                let (gx, gy) = (gcx as f32 * cell as f32 + half, gcy as f32 * cell as f32 + half);
                let (i, u) = self.intensity(gx, gy, t, sweep, energy, ripple);
                if ripple.is_some() && i <= 0.0 {
                    cells[r * cols + c] = (0.0, 0);
                    continue;
                }
                // Dither: jitter each dot a little so the field shimmers like film grain.
                let i = (i * (0.82 + 0.36 * hash(gcx, gcy + (t * 6.0) as i32))).min(1.0);
                // Skinny dots: at most ~55% of the cell, so the grid stays airy.
                // The ripple's dots match the tray icon's halo: small, and at
                // least half opaque where they show at all.
                let (radius, a) = if ripple.is_some() {
                    (half * 0.5 * i.sqrt(), (0.55 + 0.45 * i).min(1.0))
                } else {
                    (half * 0.55 * i.sqrt(), (0.35 + 0.65 * i).min(1.0))
                };
                let (rr, gg, bb) = palette(u * 2.0 + hue_shift + (gcy as f32) * 0.002);
                let col = ((a * 255.0) as u32) << 24 | (((rr * a) as u32) << 16) | (((gg * a) as u32) << 8) | (bb * a) as u32;
                cells[r * cols + c] = (radius, col);
            }
        }
        for y in 0..s.h {
            let gy = s.y + y;
            let r = (gy.div_euclid(cell) - cy0) as usize;
            let oy = gy.rem_euclid(cell);
            for x in 0..s.w {
                let gx = s.x + x;
                let c = (gx.div_euclid(cell) - cx0) as usize;
                let ox = gx.rem_euclid(cell);
                let (radius, col) = cells[r * cols + c];
                // Most of the strip is empty: skip the coverage maths there.
                if radius <= 0.0 {
                    s.pixels[(y * s.w + x) as usize] = 0;
                    continue;
                }
                let d = self.offsets[(oy * cell + ox) as usize];
                let cov = (radius - d + 0.5).clamp(0.0, 1.0);
                s.pixels[(y * s.w + x) as usize] = if cov <= 0.0 {
                    0
                } else if cov >= 1.0 {
                    col
                } else {
                    let a = ((col >> 24) as f32 * cov) as u32;
                    let rch = (((col >> 16) & 0xFF) as f32 * cov) as u32;
                    let gch = (((col >> 8) & 0xFF) as f32 * cov) as u32;
                    let bch = ((col & 0xFF) as f32 * cov) as u32;
                    a << 24 | rch << 16 | gch << 8 | bch
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip() {
        for m in [GlowMode::Off, GlowMode::Listening, GlowMode::Working, GlowMode::Ready, GlowMode::Ripple] {
            assert_eq!(GlowMode::parse(m.word()), Some(m));
        }
    }

    #[test]
    fn strips_tile_the_edges_and_glow_at_the_edge() {
        let p = Painter::new(400, 300, 1.0);
        let mut strips = p.strips();
        assert_eq!(strips.len(), 4);
        let area: i32 = strips.iter().map(|s| s.w * s.h).sum();
        assert_eq!(area, 400 * 64 * 2 + 64 * (300 - 128) * 2);
        p.paint(&mut strips[0], 1.0, 1.0, 0.0, None);
        // Something is drawn along the top edge, and it's premultiplied (rgb <= alpha).
        let lit: Vec<u32> = strips[0].pixels.iter().copied().filter(|p| *p != 0).collect();
        assert!(!lit.is_empty());
        assert!(lit.iter().all(|p| (p >> 16 & 0xFF) <= p >> 24 && (p & 0xFF) <= p >> 24));
    }

    #[test]
    fn glow_fades_in_and_out() {
        let mut g = GlowState::new();
        g.set(GlowMode::Listening, 0.0);
        for i in 0..120 {
            g.step(1.0 / 60.0, i as f64 / 60.0);
        }
        assert!(g.alpha > 0.99);
        g.set(GlowMode::Off, 2.0);
        for i in 0..300 {
            g.step(1.0 / 60.0, 2.0 + i as f64 / 60.0);
        }
        assert_eq!(g.alpha, 0.0);
    }

    #[test]
    fn a_ripple_runs_at_the_top_centre_then_turns_itself_off() {
        let p = Painter::new(1200, 800, 1.0);
        let mut strips = p.strips();
        p.paint(&mut strips[0], 0.0, 1.0, 0.0, Some(0.3));
        let lit = |s: &Strip, x0: i32, x1: i32| (0..s.h).any(|y| (x0..x1).any(|x| s.pixels[(y * s.w + x) as usize] != 0));
        assert!(lit(&strips[0], 560, 640), "lit at the top centre");
        assert!(!lit(&strips[0], 0, 100), "dark at the top-left corner");
        let mut g = GlowState::new();
        g.set(GlowMode::Ripple, 0.0);
        assert!(g.step(1.0 / 60.0, 0.1).3.is_some());
        let after = RIPPLE.as_secs_f64() + 0.05;
        assert_eq!(g.step(1.0 / 60.0, after).3, None);
        assert_eq!(g.mode, GlowMode::Off);
        assert_eq!(g.alpha, 0.0);
    }
}
