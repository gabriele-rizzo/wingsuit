//! Screenshots of a window for the vision model.

use anyhow::{Context, Result, bail};
use wingsuit_core::Rect;

/// Longest side of the image sent to the model, in pixels.
pub const MAX_SIDE: u32 = 1280;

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

/// Capture `rect` (points) as a PNG no larger than `MAX_SIDE`. Needs Screen
/// Recording access for the app Wingsuit runs from.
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
    let _ = std::process::Command::new("sips").args(["-Z", &MAX_SIDE.to_string()]).arg(&path).output();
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