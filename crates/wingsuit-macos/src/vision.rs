//! Screenshots of a window for the vision model.

use anyhow::{Context, Result, bail};
use wingsuit_core::Rect;
// Shared with the Windows backend (on macOS a frame's `screen` is in points).
pub use wingsuit_core::vision::{Frame, GRID_STEP, MAX_SIDE, ZOOM_GRID_STEP, max_side};

/// The labelled screenshot grid (`WINGSUIT_VISION_GRID`): not painted on
/// macOS yet (the screenshot comes from `screencapture`/`sips` as a PNG).
pub fn grid() -> bool {
    false
}

/// Close-ups (`zoom`) aren't available on macOS yet.
pub fn zoom(_frame: &Frame, _x: f32, _y: f32) -> Result<Vec<u8>> {
    anyhow::bail!("zoom isn't available on macOS yet")
}

/// Element marks aren't painted on macOS yet: a plain [`capture`].
pub fn capture_marked(rect: Rect, _marks: &[(Rect, usize)]) -> Result<Frame> {
    capture(rect)
}

/// Capture `rect` (points) as a PNG no larger than [`max_side`]. Needs Screen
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
    let _ = std::process::Command::new("sips").args(["-Z", &max_side().to_string()]).arg(&path).output();
    let png = std::fs::read(&path).context("reading the screenshot")?;
    let _ = std::fs::remove_file(&path);
    let (width, height) = png_size(&png).context("the screenshot is not a PNG")?;
    Ok(Frame { png: png.into(), rgb: None, width, height, screen: rect })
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
    fn reads_png_header() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((640, 480)));
        assert_eq!(png_size(b"nope"), None);
    }
}