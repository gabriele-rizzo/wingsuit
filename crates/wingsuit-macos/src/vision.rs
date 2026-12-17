//! Screenshots of a window for the vision model.

use anyhow::{Context, Result, bail};
use wingsuit_core::Rect;

/// Longest side of the image sent to the model, in pixels.
/// 1024: as accurate as 1280 in the precision eval (grid cells, 12 px words,
/// 18 px icons, a slider), about 15% cheaper per smart step.
pub const MAX_SIDE: u32 = 1024;

/// Longest side of a screenshot sent to the model: `MAX_SIDE`, or
/// `WINGSUIT_VISION_MAX_SIDE` (256-4096) to trade accuracy for tokens
/// (image tokens grow with the area).
pub fn max_side() -> u32 {
    static SIDE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *SIDE.get_or_init(|| std::env::var("WINGSUIT_VISION_MAX_SIDE").ok().and_then(|v| v.trim().parse().ok()).map(|v: u32| v.clamp(256, 4096)).unwrap_or(MAX_SIDE))
}
#[derive(Clone)]
pub struct Frame {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Screen rectangle the image covers (points).
    pub screen: Rect,
}

impl Frame {
    /// Screenshot pixel -> screen point.
    pub fn to_screen(&self, x: f32, y: f32) -> (i32, i32) {
        let sx = self.screen.left as f32 + x.clamp(0.0, self.width as f32 - 1.0) * (self.screen.right - self.screen.left) as f32 / self.width as f32;
        let sy = self.screen.top as f32 + y.clamp(0.0, self.height as f32 - 1.0) * (self.screen.bottom - self.screen.top) as f32 / self.height as f32;
        (sx.round() as i32, sy.round() as i32)
    }
}

/// Capture `rect` (points) as a PNG no larger than [`max_side`]. Needs Screen
/// Recording access for the app Wingsuit runs from.
/// Grid spacing in screenshot pixels (see the Windows backend).
pub const GRID_STEP: u32 = 100;

/// The labelled screenshot grid (`WINGSUIT_VISION_GRID`): not painted on
/// macOS yet (the screenshot comes from `screencapture`/`sips` as a PNG).
pub fn grid() -> bool {
    false
}

/// Grid spacing on a close-up, in screenshot pixels (see the Windows backend).
pub const ZOOM_GRID_STEP: u32 = 10;

/// Close-ups (`zoom`) aren't available on macOS yet.
pub fn zoom(_frame: &Frame, _x: f32, _y: f32) -> Result<Vec<u8>> {
    anyhow::bail!("zoom isn't available on macOS yet")
}

/// Element marks aren't painted on macOS yet: a plain [`capture`].
pub fn capture_marked(rect: Rect, _marks: &[(Rect, usize)]) -> Result<Frame> {
    capture(rect)
}

pub fn capture(rect: Rect) -> Result<Frame> {
    if rect.is_empty() {
        bail!("nothing to capture: the window has no area");
    }
    let path = std::env::temp_dir().join(format!("wingsuit-shot-{}.png", std::process::id()));
    let region = format!("{},{},{},{}", rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top);
    let ok = std::process::Command::new("screencapture")
        .args(["-x", "-t", "png", "-R", &region])
        .arg(&path)
        .status()
        .context("running screencapture")?
        .success();
    if !ok || !path.exists() {
        bail!("screenshot failed: give the app you run Wingsuit from Screen Recording access (System Settings > Privacy & Security)");
    }
    // Retina captures are 2x: scale down to what the model needs.
    let _ = std::process::Command::new("sips").args(["-Z", &max_side().to_string()]).arg(&path).output();
    let png = std::fs::read(&path).context("reading the screenshot")?;
    let _ = std::fs::remove_file(&path);
    let (width, height) = png_size(&png).context("the screenshot is not a PNG")?;
    Ok(Frame { png, width, height, screen: rect })
}

/// Width and height from a PNG's IHDR chunk.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(png[20..24].try_into().ok()?);
    Some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_pixels_to_points() {
        let f = Frame { png: vec![], width: 1000, height: 500, screen: Rect { left: 100, top: 50, right: 600, bottom: 300 } };
        assert_eq!(f.to_screen(0.0, 0.0), (100, 50));
        assert_eq!(f.to_screen(500.0, 250.0), (350, 175));
    }

    #[test]
    fn reads_png_header() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((640, 480)));
        assert_eq!(png_size(b"nope"), None);
    }
}